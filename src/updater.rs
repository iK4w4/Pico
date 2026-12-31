//! Auto-update shell: network, staging, swap, rollback.
//! Decisions live in `core::update`; this module only
//! executes them. The only requests ever made are the public
//! latest-release JSON and, on the user's click, the release
//! asset. Profile, state, session and downloads are never
//! touched: an update replaces only the exe, with the
//! previous exe kept beside it until the new copy proves it
//! can start.
//!
//! A managed copy (installed by WinGet, or in Program
//! Files — see `core::install`) never downloads, stages,
//! swaps, rolls back, or deletes anything beside the exe:
//! checking stays available, and the upgrade command
//! replaces the exe instead. Every entry point below
//! that could write beside the exe refuses first.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use pico_core::core::install::{classify_exe, self_update_block_reason, InstallKind};
use pico_core::core::update::{
    carried_blocked_version, checksum_preflight, clean_exit_resets_attempts,
    confirm_may_delete_old, corrupt_journal_refusal, install_guard, journal_install_block,
    launch_action_for_kind, next_quarantine_name, parse_release_json,
    pending_journal_blocks_download, staged_install_guard, verify_download, versions_equal,
    Journal, JournalInstallBlock, JournalReadKind, LaunchAction, Release, ReleaseAsset,
    MAX_EXE_BYTES, MAX_UPDATE_ATTEMPTS, RELEASES_API, UPDATED_ARG, UPDATE_HOSTS,
};
use pico_core::core::{persist, state};

use crate::winhttp::{fetch_range_ex, FetchError};

pub fn current_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// This copy's install kind, for the update surfaces
/// and diagnostics. Portable when the exe path cannot
/// be resolved; the write paths below resolve the exe
/// themselves and refuse when they cannot.
pub fn install_kind() -> InstallKind {
    pico_core::core::install::current_kind()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Progress {
    Downloading { done: u64, total: u64 },
    Verifying,
    Staged,
}

#[derive(Clone, Debug)]
pub struct Staged {
    pub path: PathBuf,
    pub version: String,
    /// Expected SHA-256 and size from the release asset,
    /// re-verified against the staged file at install time:
    /// what was verified at download must still be what gets
    /// swapped in.
    pub sha256: String,
    pub size: u64,
}

pub enum LaunchGate {
    Run,
    RolledBack(PathBuf),
}

// --- Journal IO (data folder, never beside the exe) ---

fn journal_path() -> PathBuf {
    state::pico_dir().join("update.json")
}

enum JournalRead {
    Missing,
    Corrupt,
    Present(Journal),
}

impl JournalRead {
    fn kind(&self) -> JournalReadKind {
        match self {
            JournalRead::Missing => JournalReadKind::Missing,
            JournalRead::Corrupt => JournalReadKind::Corrupt,
            JournalRead::Present(_) => JournalReadKind::Present,
        }
    }
}

/// Read the journal with NO side effects. Quarantining a
/// corrupt journal is the launch gate's job alone: a read
/// on the download/install path must see Corrupt and refuse
/// (see `corrupt_journal_refusal`), never silently clear
/// the record and proceed over the rollback copy it may
/// protect. Diagnostics reads must not mutate either.
fn read_journal_state() -> JournalRead {
    let path = journal_path();
    let file = match std::fs::File::open(&path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return JournalRead::Missing,
        Err(_) => return JournalRead::Corrupt,
    };
    let mut bytes = Vec::new();
    if file.take(64 * 1024 + 1).read_to_end(&mut bytes).is_err() {
        return JournalRead::Corrupt;
    }
    if bytes.len() > 64 * 1024 {
        return JournalRead::Corrupt;
    }
    match serde_json::from_slice::<Journal>(&bytes) {
        Ok(journal) => JournalRead::Present(journal),
        Err(_) => JournalRead::Corrupt,
    }
}

fn read_journal() -> Option<Journal> {
    match read_journal_state() {
        JournalRead::Present(journal) => Some(journal),
        JournalRead::Missing | JournalRead::Corrupt => None,
    }
}

/// Move a corrupt journal aside under the first free
/// quarantine name, never overwriting an earlier one.
/// Returns whether the journal path is now clear; on
/// failure the corrupt record stays and download/install
/// keep refusing until it can be moved.
fn quarantine_journal(path: &Path) -> bool {
    let existing: Vec<String> = path
        .parent()
        .and_then(|dir| std::fs::read_dir(dir).ok())
        .map(|entries| {
            entries
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    let dest = path.with_file_name(next_quarantine_name(&existing));
    std::fs::rename(path, dest).is_ok()
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn write_journal(journal: &Journal) -> Result<(), String> {
    let path = journal_path();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("could not write the update record: {e}"))?;
    }
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let tmp = path.with_extension(format!(
        "json.tmp-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let text = serde_json::to_string(journal)
        .map_err(|e| format!("could not write the update record: {e}"))?;
    let written = (|| -> std::io::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()
    })();
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("could not write the update record: {e}"));
    }
    persist::durable_replace(&tmp, &path)
        .map_err(|e| format!("could not write the update record: {e}"))
}

/// Remove the journal; true when it is gone afterwards
/// (removed now, or already absent). Callers that would
/// delete the rollback `.old` on the journal's say-so
/// must check this: a journal that could not be cleared
/// still describes a pending swap.
fn clear_journal() -> bool {
    match std::fs::remove_file(journal_path()) {
        Ok(()) => true,
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
    }
}

/// Version rolled back from, if the journal remembers one for
/// this exe. It is never auto-offered again.
pub fn blocked_version() -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    let journal = read_journal()?;
    if journal.applies_to(&exe.to_string_lossy()) && !journal.blocked_version.is_empty() {
        Some(journal.blocked_version)
    } else {
        None
    }
}

// --- Exe-side paths ---

fn old_exe_path(exe: &Path) -> PathBuf {
    let mut s = exe.as_os_str().to_os_string();
    s.push(".old");
    PathBuf::from(s)
}

fn old_marker_path(exe: &Path) -> PathBuf {
    let mut s = exe.as_os_str().to_os_string();
    s.push(".old.marker");
    PathBuf::from(s)
}

fn marker_is_ours(exe: &Path) -> bool {
    let path = old_marker_path(exe);
    let Ok(file) = std::fs::File::open(&path) else {
        return false;
    };
    let mut bytes = Vec::new();
    if file.take(1025).read_to_end(&mut bytes).is_err() || bytes.len() > 1024 {
        return false;
    }
    String::from_utf8(bytes).is_ok_and(|t| t.trim_start_matches('\u{feff}').trim() == "pico update")
}

fn write_old_marker(exe: &Path) -> Result<(), String> {
    let path = old_marker_path(exe);
    if let Ok(meta) = std::fs::symlink_metadata(&path) {
        if meta.file_type().is_symlink() {
            std::fs::remove_file(&path)
                .map_err(|e| format!("could not replace marker link: {e}"))?;
        } else if !meta.is_file() {
            return Err("the update marker path is not a file".into());
        }
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&path)
        .map_err(|e| format!("could not write the update marker: {e}"))?;
    file.write_all(b"pico update")
        .and_then(|()| file.sync_all())
        .map_err(|e| format!("could not write the update marker: {e}"))
}

// --- Update lock: one installer / one attempt counter ---
// Fail-closed for install; a launch that cannot take the
// lock simply does not count an attempt (another copy is
// already handling the update).

struct UpdateLock {
    path: PathBuf,
    token: String,
}

impl Drop for UpdateLock {
    fn drop(&mut self) {
        // Remove only our own lock: if a stale-break replaced
        // the file while we held it, the file now there is
        // another holder's and must survive our drop.
        let ours = std::fs::File::open(&self.path)
            .and_then(|f| {
                let mut bytes = Vec::new();
                f.take(256).read_to_end(&mut bytes)?;
                Ok(bytes)
            })
            .is_ok_and(|bytes| String::from_utf8_lossy(&bytes).trim() == self.token);
        if ours {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

fn lock_token() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!(
        "{}-{}-{}",
        std::process::id(),
        nanos,
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

fn acquire_lock() -> Option<UpdateLock> {
    let path = state::pico_dir().join("update.lock");
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    for _ in 0..2 {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut file) => {
                let token = lock_token();
                let _ = write!(file, "{token}");
                let _ = file.sync_all();
                return Some(UpdateLock { path, token });
            }
            Err(_) => {
                // Stale lock from a crashed holder: break it
                // only when it is plainly old. A stale empty
                // directory at the lock path (left by another
                // tool or a crashed mkdir-lock) is removed as
                // a directory; a non-empty one is left alone
                // (remove_dir fails on it) and we stay out.
                let Ok(meta) = std::fs::symlink_metadata(&path) else {
                    return None;
                };
                let stale = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.elapsed().ok())
                    .is_some_and(|age| age.as_secs() > 180);
                if !stale {
                    return None;
                }
                let removed = if meta.is_dir() {
                    std::fs::remove_dir(&path)
                } else {
                    std::fs::remove_file(&path)
                };
                if removed.is_err() {
                    return None;
                }
                continue;
            }
        }
    }
    None
}

// --- Network ---

fn github_headers() -> Vec<(String, String)> {
    vec![
        ("Accept".into(), "application/vnd.github+json".into()),
        ("X-GitHub-Api-Version".into(), "2022-11-28".into()),
    ]
}

fn status_error(status: u16, retry_after: Option<&str>) -> String {
    match status {
        404 => "no GitHub release found yet".into(),
        // Only a plain delay-seconds value is echoed: the
        // header is server-controlled text and must not be
        // interpolated into a user-facing (and logged)
        // message verbatim.
        403 | 429 => match retry_after.filter(|v| {
            !v.is_empty() && v.len() <= 10 && v.bytes().all(|b| b.is_ascii_digit())
        }) {
            Some(secs) => format!(
                "GitHub is rate-limiting update checks (HTTP {status}); try again in about {secs} seconds"
            ),
            None => format!(
                "GitHub is rate-limiting update checks (HTTP {status}); try again later"
            ),
        },
        _ => format!("GitHub answered HTTP {status}"),
    }
}

pub fn check_latest() -> Result<Release, String> {
    let mut body: Vec<u8> = Vec::new();
    let outcome = fetch_range_ex(
        RELEASES_API,
        None,
        None,
        None,
        &|_| None,
        None,
        &|| false,
        &mut |chunk| {
            if body.len() + chunk.len() > 2 * 1024 * 1024 {
                return Err("release data larger than allowed".into());
            }
            body.extend_from_slice(chunk);
            Ok(())
        },
        &github_headers(),
        Some(UPDATE_HOSTS),
    )
    .map_err(|e| match e {
        FetchError::Stopped => "cancelled".to_string(),
        FetchError::Failed(m) => m,
    })?;
    if outcome.status != 200 {
        return Err(status_error(outcome.status, outcome.header("Retry-After")));
    }
    let text = String::from_utf8(body).map_err(|_| "release data is not text".to_string())?;
    parse_release_json(&text)
}

// --- Download + stage ---

fn staging_dir(exe: &Path) -> Result<PathBuf, String> {
    Ok(exe
        .parent()
        .ok_or("this program has no folder to update in")?
        .join("Pico-update"))
}

/// Prove the exe folder is writable before any download, and
/// sweep staged exes a crashed attempt left behind. A planted
/// link at the folder path is removed, never written through.
fn prepare_staging_dir(dir: &Path) -> Result<(), String> {
    if let Ok(meta) = std::fs::symlink_metadata(dir) {
        if meta.file_type().is_symlink() {
            std::fs::remove_file(dir)
                .map_err(|e| format!("could not clear the update folder link: {e}"))?;
        } else if !meta.is_dir() {
            return Err(
                "the update folder beside Pico exists and is not a folder; move it away, then retry. Nothing was changed"
                    .into(),
            );
        }
    }
    let unwritable = |e: std::io::Error| {
        format!(
            "the folder Pico is in cannot be written to ({e}). Move Pico.exe to a folder you can write to, then retry. Nothing was changed"
        )
    };
    std::fs::create_dir_all(dir).map_err(unwritable)?;
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            // Sweep only files plainly abandoned (>24h):
            // another Pico copy — or this same process, from
            // an earlier download_and_stage awaiting its
            // install click — may have a staged exe here it
            // is about to install, and deleting it would
            // break that install.
            let Some(owner) = name
                .strip_prefix("Pico-new-")
                .and_then(|rest| rest.split('-').next())
                .and_then(|pid| pid.parse::<u32>().ok())
                .filter(|_| name.ends_with(".exe"))
            else {
                continue;
            };
            // This process's own staged exe is never
            // swept, however long it has awaited its
            // install click: deleting it would break the
            // install this very process is about to run.
            if owner == std::process::id() {
                continue;
            }
            let abandoned = entry
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age.as_secs() > 24 * 60 * 60);
            if abandoned {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
    static PROBE_COUNTER: AtomicU64 = AtomicU64::new(0);
    // Unique per call: a probe leftover from a crashed run
    // (or a reused pid) must not make a writable folder
    // look unwritable through create_new.
    let probe = dir.join(format!(
        ".write-probe-{}-{}",
        std::process::id(),
        PROBE_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
        .and_then(|f| f.sync_all());
    let _ = std::fs::remove_file(&probe);
    written.map_err(unwritable)
}

/// Pre-download probe of the rollback-copy state, so a doomed
/// install is refused before spending the bandwidth: an
/// unmarked `.old` (the user's own file) blocks the swap, and
/// a marked `.old` that is still running/locked cannot be
/// removed at swap time. Also probes the update lock: another
/// copy mid-update means this download would race it.
fn probe_before_download(exe: &Path) -> Result<(), String> {
    let old = old_exe_path(exe);
    if std::fs::symlink_metadata(&old).is_ok() {
        if !marker_is_ours(exe) {
            return Err(
                "a previous-exe copy beside Pico was not left by an update; move or delete it, then retry. Nothing was changed"
                    .into(),
            );
        }
        // A running image cannot be opened for writing on
        // Windows; a marked .old that refuses a write open is
        // still running (or locked) and the swap would fail
        // removing it. Open without truncating, then close.
        if std::fs::OpenOptions::new().write(true).open(&old).is_err() {
            return Err(
                "the previous Pico copy is still running or locked; close other Pico windows, then retry. Nothing was downloaded"
                    .into(),
            );
        }
    }
    match acquire_lock() {
        Some(_probe) => Ok(()),
        None => Err(
            "another Pico copy is updating right now; close other Pico windows, wait for it to finish, then retry. Nothing was downloaded"
                .into(),
        ),
    }
}

pub fn download_and_stage(
    release: &Release,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(Progress),
) -> Result<Staged, String> {
    let exe = std::env::current_exe()
        .map_err(|e| format!("could not find this program's own file: {e}"))?;
    // Managed copies never download or stage beside the
    // exe. Refuse before the journal, the staging probe,
    // and the network: checking was the whole offer.
    if let Some(why) = self_update_block_reason(&exe) {
        return Err(why);
    }
    install_guard(release, current_version())?;
    checksum_preflight(release)?;
    let asset = release
        .asset
        .as_ref()
        .ok_or("this release has no Pico.exe to install")?;
    // A corrupt journal is never treated as no journal: it
    // may be the pending record of a swap that already
    // landed, and staging over it would endanger the
    // rollback copy. Refuse; one relaunch quarantines it.
    let journal_state = read_journal_state();
    if let Some(why) = corrupt_journal_refusal(journal_state.kind()) {
        return Err(why.into());
    }
    let journal = match journal_state {
        JournalRead::Present(journal) => Some(journal),
        JournalRead::Missing | JournalRead::Corrupt => None,
    };
    // A pending journal for this exe (any version) means a
    // swap already landed and awaits its healthy-start proof:
    // staging another install would endanger the rollback
    // copy, whatever version it names.
    if pending_journal_blocks_download(journal.as_ref(), &exe.to_string_lossy()) {
        return Err(
            "an update is already installed and awaiting its first healthy start; close and open Pico to use it. Nothing was downloaded"
                .into(),
        );
    }
    // A rolled-back version is refused before the bandwidth
    // is spent, not only at install time.
    let blocked = journal
        .as_ref()
        .filter(|j| j.applies_to(&exe.to_string_lossy()))
        .map(|j| j.blocked_version.as_str())
        .unwrap_or("");
    staged_install_guard(&release.version, current_version(), blocked)?;
    probe_before_download(&exe)?;
    let dir = staging_dir(&exe)?;
    prepare_staging_dir(&dir)?;
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let staged = dir.join(format!(
        "Pico-new-{}-{}.exe",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let total = asset.size;
    progress(Progress::Downloading { done: 0, total });
    let result = (|| -> Result<(), String> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&staged)
            .map_err(|e| format!("could not write the update beside Pico: {e}"))?;
        let mut done: u64 = 0;
        let outcome = fetch_range_ex(
            &asset.url,
            None,
            None,
            None,
            &|_| None,
            None,
            &|| cancel.load(Ordering::Relaxed),
            &mut |chunk| {
                done = done.saturating_add(chunk.len() as u64);
                if done > MAX_EXE_BYTES as u64 || done > total {
                    return Err("the download is larger than the release says".into());
                }
                file.write_all(chunk)
                    .map_err(|e| format!("could not write the update beside Pico: {e}"))?;
                progress(Progress::Downloading { done, total });
                Ok(())
            },
            &github_headers(),
            Some(UPDATE_HOSTS),
        )
        .map_err(|e| match e {
            FetchError::Stopped => "cancelled".to_string(),
            FetchError::Failed(m) => m,
        })?;
        if outcome.status != 200 {
            return Err(status_error(outcome.status, outcome.header("Retry-After")));
        }
        file.sync_all()
            .map_err(|e| format!("could not write the update beside Pico: {e}"))?;
        drop(file);
        progress(Progress::Verifying);
        // Verify what is on disk, not what was in flight.
        let bytes = std::fs::read(&staged)
            .map_err(|e| format!("could not read back the downloaded update: {e}"))?;
        verify_download(&bytes, asset)
    })();
    if let Err(e) = result {
        let _ = std::fs::remove_file(&staged);
        return Err(e);
    }
    progress(Progress::Staged);
    Ok(Staged {
        path: staged,
        version: release.version.clone(),
        sha256: asset.sha256.clone().unwrap_or_default(),
        size: asset.size,
    })
}

// --- Swap ---

/// Rename with durability: on Windows `MoveFileExW` with
/// `MOVEFILE_WRITE_THROUGH` (plus `MOVEFILE_REPLACE_EXISTING`
/// where the destination is being replaced), so a power loss
/// cannot roll the swap back; elsewhere `fs::rename`.
#[cfg(windows)]
fn durable_rename(from: &Path, to: &Path, replace: bool) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
    };
    let wide = |p: &Path| -> Vec<u16> {
        p.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    };
    let from_w = wide(from);
    let to_w = wide(to);
    let flags = if replace {
        MOVEFILE_WRITE_THROUGH | MOVEFILE_REPLACE_EXISTING
    } else {
        MOVEFILE_WRITE_THROUGH
    };
    // SAFETY: both buffers are NUL-terminated wide strings
    // that outlive the call; a zero return is converted
    // from the thread's last-error code.
    let ok = unsafe { MoveFileExW(from_w.as_ptr(), to_w.as_ptr(), flags) };
    if ok != 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(not(windows))]
fn durable_rename(from: &Path, to: &Path, _replace: bool) -> std::io::Result<()> {
    std::fs::rename(from, to)
}

/// First free `exe` + `suffix` name: `Pico.exe.new`,
/// then `Pico.exe.new2`, `.new3`, … A pre-existing file
/// at the plain name is the user's own and is never
/// truncated by a copy fallback — the same probing the
/// `.failed` name has always done. Callers keep the
/// probed path for every cleanup, so a failure removes
/// only the copy this run made.
fn free_suffixed_path(exe: &Path, suffix: &str) -> PathBuf {
    let mut candidate = exe.as_os_str().to_os_string();
    candidate.push(suffix);
    let mut path = PathBuf::from(candidate);
    let mut n = 2u32;
    while path.exists() {
        let mut candidate = exe.as_os_str().to_os_string();
        candidate.push(format!("{suffix}{n}"));
        path = PathBuf::from(candidate);
        n += 1;
    }
    path
}

/// Replace `exe` with `staged`: running exe -> .old, staged
/// -> exe. Windows allows renaming a running image; it is
/// never overwritten in place. Any failure restores the
/// original, and says plainly if even that failed. The
/// error flag marks a failed restore (exe may be absent,
/// only `.old` remains): the journal must stay pending.
fn replace_exe(exe: &Path, staged: &Path) -> Result<(), (String, bool)> {
    let old = old_exe_path(exe);
    let ours = marker_is_ours(exe);
    if old.exists() && !ours {
        return Err((
            "a previous-exe copy beside Pico was not left by an update; move or delete it, then retry. Nothing was changed"
                .into(),
            false,
        ));
    }
    if old.exists() {
        std::fs::remove_file(&old).map_err(|e| {
            (
                format!(
                    "could not remove the previous update copy ({e}); close other Pico windows, then retry. Nothing was changed"
                ),
                false,
            )
        })?;
    }
    // Marker first: a crash after the rename still proves the
    // .old file is ours. Marker failure aborts before the exe
    // moves, never after.
    write_old_marker(exe).map_err(|e| (e, false))?;
    if let Err(e) = durable_rename(exe, &old, false) {
        if !ours {
            let _ = std::fs::remove_file(old_marker_path(exe));
        }
        return Err((format!("could not move the current exe aside: {e}"), false));
    }
    match durable_rename(staged, exe, true).or_else(|_| {
        // Copy fallback (cross-volume staged file): build
        // beside the exe, fsync, then rename — copying
        // straight onto `exe` would leave a torn partial
        // exe at the launch path on failure/power loss.
        let temp = free_suffixed_path(exe, ".new");
        std::fs::copy(staged, &temp)
            .and_then(|_| {
                std::fs::OpenOptions::new()
                    .write(true)
                    .open(&temp)
                    .and_then(|f| f.sync_all())
            })
            .and_then(|_| durable_rename(&temp, exe, true))
            .inspect_err(|_| {
                let _ = std::fs::remove_file(&temp);
            })?;
        let _ = std::fs::remove_file(staged);
        Ok::<(), std::io::Error>(())
    }) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = std::fs::remove_file(exe);
            match durable_rename(&old, exe, true) {
                Ok(()) => {
                    let _ = std::fs::remove_file(old_marker_path(exe));
                    Err((
                        format!("could not install the new exe, original restored: {e}"),
                        false,
                    ))
                }
                Err(restore) => Err((
                    format!(
                        "could not install the new exe ({e}) and could not restore the original ({restore}); the previous exe is beside Pico with .old added to its name - rename it back to Pico.exe"
                    ),
                    true,
                )),
            }
        }
    }
}

/// Swap a staged, verified update in and write the pending
/// journal. Returns the exe to spawn. Refuses outright while
/// a pending journal exists: retrying an install whose swap
/// already landed would destroy the rollback copy.
pub fn install_staged(staged: &Staged) -> Result<PathBuf, String> {
    let exe = std::env::current_exe()
        .map_err(|e| format!("could not find this program's own file: {e}"))?;
    // A staged file can only exist from a portable era
    // (or another copy): a managed copy never swaps it
    // in, whatever it holds. Refuse before the lock,
    // the journal, and any rename beside the exe.
    if let Some(why) = self_update_block_reason(&exe) {
        return Err(why);
    }
    let _lock = acquire_lock()
        .ok_or("another Pico copy is updating right now; wait for it to finish, then retry")?;
    // Under the lock, re-read the journal: a pending journal
    // for this exe means a swap already landed (or is in
    // flight) awaiting its healthy-start proof, and a second
    // install would destroy the rollback copy. Refuse
    // regardless of whether the staged file still exists. A
    // pending journal for a different exe copy is never
    // overwritten either. A corrupt journal refuses too:
    // it may be that pending record, unreadable, and
    // installing over it would destroy the `.old` copy it
    // protects. One relaunch quarantines it.
    let existing_state = read_journal_state();
    if let Some(why) = corrupt_journal_refusal(existing_state.kind()) {
        return Err(why.into());
    }
    let existing = match existing_state {
        JournalRead::Present(journal) => Some(journal),
        JournalRead::Missing | JournalRead::Corrupt => None,
    };
    match journal_install_block(existing.as_ref(), &exe.to_string_lossy()) {
        JournalInstallBlock::ThisExePending => {
            return Err(
                "an update is already installed and awaiting its first healthy start; close and open Pico to use it. Nothing was changed"
                    .into(),
            );
        }
        JournalInstallBlock::OtherExePending => {
            return Err(
                "another Pico copy has an update awaiting its first healthy start; open that copy once, then retry. Nothing was changed"
                    .into(),
            );
        }
        JournalInstallBlock::None => {}
    }
    // Re-check the staged version itself: strictly newer
    // than this copy and not the blocked rolled-back
    // version. The offer-time guard is stale by now — this
    // copy may have been upgraded by hand since staging, or
    // the staged version rolled back from.
    let blocked = existing
        .as_ref()
        .filter(|j| j.applies_to(&exe.to_string_lossy()))
        .map(|j| j.blocked_version.as_str())
        .unwrap_or("");
    staged_install_guard(&staged.version, current_version(), blocked)?;
    // Re-verify the staged file against the release checksum
    // and size before any rename: what was verified at
    // download must still be what gets swapped in.
    let bytes = std::fs::read(&staged.path)
        .map_err(|_| "the staged update is gone or unreadable; download it again".to_string())?;
    verify_download(
        &bytes,
        &ReleaseAsset {
            name: "Pico.exe".into(),
            url: String::new(),
            size: staged.size,
            sha256: Some(staged.sha256.clone()),
        },
    )?;
    // Journal before the swap, so a crash mid-swap still
    // leaves a record bound to this exe and version pair. The
    // blocked-version memory is preserved across the install.
    let blocked = carried_blocked_version(existing.as_ref(), &exe.to_string_lossy());
    let mut journal = Journal::new(
        exe.to_string_lossy().into_owned(),
        current_version().to_string(),
        staged.version.clone(),
    );
    journal.blocked_version = blocked;
    write_journal(&journal)?;
    if let Err((e, restore_failed)) = replace_exe(&exe, &staged.path) {
        // Swap refused before/without landing: the journal
        // must not count attempts against the old exe. A
        // failed restore is the exception: only `.old`
        // may remain, so the pending record stays.
        if !restore_failed {
            let mut kept = journal.clone();
            kept.pending = false;
            let _ = write_journal(&kept);
        }
        return Err(e);
    }
    let _ = std::fs::remove_dir(staging_dir(&exe).unwrap_or_default());
    Ok(exe)
}

// --- Launch gate, confirm, rollback ---

/// Called once per launch, after the log opens and before
/// migration/state/profile work. Counts unproven starts of a
/// swapped-in copy; past the limit, restores the previous
/// exe and reports it so the caller relaunches that instead.
/// A managed copy does none of that: a pending record from
/// a portable era at this exe path settles in the data
/// folder, a record bound to another copy is left exactly
/// as it is, and nothing beside the exe is swapped or
/// deleted either way.
pub fn launch_gate() -> LaunchGate {
    let Ok(exe) = std::env::current_exe() else {
        return LaunchGate::Run;
    };
    let kind = classify_exe(&exe);
    // Corrupt journal: quarantine it and run the current
    // exe. Never blind-rollback on unreadable state, and
    // never delete the `.old` copy it may protect. This is
    // the one place quarantine happens, so download/install
    // can refuse on Corrupt until a relaunch clears it.
    let journal = match read_journal_state() {
        JournalRead::Missing => return LaunchGate::Run,
        JournalRead::Corrupt => {
            let quarantined = quarantine_journal(&journal_path());
            if kind.managed() {
                crate::log::info(if quarantined {
                    "update: managed install — unreadable update record quarantined in the data folder; nothing beside the exe was swapped or deleted"
                } else {
                    "update: managed install — unreadable update record could not be quarantined; nothing beside the exe was swapped or deleted"
                });
            }
            return LaunchGate::Run;
        }
        JournalRead::Present(journal) => journal,
    };
    match launch_action_for_kind(
        Some(&journal),
        &exe.to_string_lossy(),
        current_version(),
        now_ms(),
        kind,
    ) {
        LaunchAction::Run => return LaunchGate::Run,
        LaunchAction::LeaveOtherCopyAndRun => {
            crate::log::info(
                "update: managed install — a pending update record belongs to another Pico copy; left untouched, no rollback or deletion",
            );
            return LaunchGate::Run;
        }
        _ => {}
    }
    // Serialize across copies; a launch that cannot take the
    // lock does not count or roll back (another copy is
    // already handling the update).
    let Some(_lock) = acquire_lock() else {
        return LaunchGate::Run;
    };
    // Re-read and re-evaluate under the lock: the journal may
    // have changed since the first read (another copy counted
    // the last attempt, confirmed healthy, or cleared it).
    // Act on the fresh state only: rollback-due rolls back
    // instead of counting, confirmed/cleared runs without
    // counting.
    let Some(mut journal) = read_journal() else {
        return LaunchGate::Run;
    };
    match launch_action_for_kind(
        Some(&journal),
        &exe.to_string_lossy(),
        current_version(),
        now_ms(),
        kind,
    ) {
        LaunchAction::Run => LaunchGate::Run,
        LaunchAction::LeaveOtherCopyAndRun => {
            // The record changed hands between the reads:
            // another copy's pending update is not this
            // managed copy's to settle.
            crate::log::info(
                "update: managed install — a pending update record belongs to another Pico copy; left untouched, no rollback or deletion",
            );
            LaunchGate::Run
        }
        LaunchAction::SettleAndRun => {
            // Not running the to-version: the swap never
            // landed (or another copy was restored by hand).
            // Settle the record and run; the `.old` copy is
            // left exactly as it is. A managed copy settles
            // its own portable-era record the same way,
            // whatever version is running.
            let settled = journal.settled(current_version());
            if settled.blocked_version.is_empty() {
                clear_journal();
            } else {
                let _ = write_journal(&settled);
            }
            if kind.managed() {
                crate::log::info(
                    "update: managed install — pending update record settled without swapping or deleting the previous-exe copy; the upgrade command owns this copy",
                );
            }
            LaunchGate::Run
        }
        LaunchAction::ClearAndRun => {
            journal.pending = false;
            journal.confirmed = true;
            journal.attempts = 0;
            journal.last_attempt_ms = 0;
            // The `.old` copy goes only once the journal
            // transition landed: if the clear/write failed,
            // the on-disk journal still says pending and
            // the rollback copy must survive for it.
            let journal_done = if journal.blocked_version.is_empty() {
                clear_journal()
            } else {
                write_journal(&journal).is_ok()
            };
            if journal_done {
                cleanup_old(&exe);
            }
            LaunchGate::Run
        }
        action @ (LaunchAction::CountAndRun | LaunchAction::Rollback) => {
            let rollback = if matches!(action, LaunchAction::CountAndRun) {
                // Below the limit a failed journal write
                // still runs (availability over bookkeeping,
                // next launch counts again). At the limit
                // it must not grant another uncounted
                // launch of a crashing update forever:
                // roll back now instead.
                journal.attempts = journal.attempts.saturating_add(1);
                journal.last_attempt_ms = now_ms();
                write_journal(&journal).is_err() && journal.attempts >= MAX_UPDATE_ATTEMPTS
            } else {
                true
            };
            if !rollback {
                return LaunchGate::Run;
            }
            match rollback_to_old(&exe) {
                RollbackOutcome::RolledBack => {
                    journal.pending = false;
                    journal.confirmed = false;
                    journal.attempts = 0;
                    journal.last_attempt_ms = 0;
                    journal.blocked_version = journal.to_version.clone();
                    let _ = write_journal(&journal);
                    LaunchGate::RolledBack(exe)
                }
                RollbackOutcome::NoCopy => {
                    // Nothing safe to roll back to: stop counting
                    // forever, keep the current exe, block the
                    // version from auto-offer.
                    journal.pending = false;
                    journal.attempts = 0;
                    journal.last_attempt_ms = 0;
                    journal.blocked_version = journal.to_version.clone();
                    let _ = write_journal(&journal);
                    LaunchGate::Run
                }
                RollbackOutcome::Failed => {
                    // A rollback copy exists but a rename failed
                    // (transient lock/AV race): keep the journal
                    // pending and unblocked so the next launch
                    // retries, instead of settling forever on
                    // the crashing update.
                    crate::log::info(
                    "update: rollback rename failed; pending record kept for retry on next launch",
                );
                    LaunchGate::Run
                }
            }
        }
    }
}

/// How a rollback attempt ended. `NoCopy` (no owned .old)
/// and `Failed` (a rename failed transiently) must not
/// be conflated: only the former may settle the journal.
enum RollbackOutcome {
    RolledBack,
    NoCopy,
    Failed,
}

/// Restore .old as the exe. Ownership first: an unmarked
/// .old is the user's own file and is never moved. The
/// failed exe is kept as .failed, never deleted blind.
fn rollback_to_old(exe: &Path) -> RollbackOutcome {
    let old = old_exe_path(exe);
    if !marker_is_ours(exe) || !old.exists() {
        return RollbackOutcome::NoCopy;
    }
    let failed = free_suffixed_path(exe, ".failed");
    if durable_rename(exe, &failed, false).is_err() {
        return RollbackOutcome::Failed;
    }
    if durable_rename(&old, exe, true).is_err() {
        // Put the current exe back. If the rename stays
        // locked, a synced temp copy can still restore a
        // launchable exe (keeping the journal pending for
        // a retry is useless with no exe to launch).
        if durable_rename(&failed, exe, true).is_err() {
            let temp = free_suffixed_path(exe, ".restore");
            let restored = std::fs::copy(&failed, &temp)
                .and_then(|_| {
                    std::fs::OpenOptions::new()
                        .write(true)
                        .open(&temp)
                        .and_then(|f| f.sync_all())
                })
                .and_then(|_| durable_rename(&temp, exe, true));
            if restored.is_err() {
                let _ = std::fs::remove_file(&temp);
                crate::log::info(
                    "update: rollback failed and the current exe could not be restored; .failed and .old copies remain beside it",
                );
            }
        }
        return RollbackOutcome::Failed;
    }
    let _ = std::fs::remove_file(old_marker_path(exe));
    RollbackOutcome::RolledBack
}

fn cleanup_old(exe: &Path) {
    if !marker_is_ours(exe) {
        return;
    }
    let old = old_exe_path(exe);
    // Marker goes only once the old exe is actually gone, so
    // a failed delete never orphans an unmarked .old.
    if !old.exists() || std::fs::remove_file(&old).is_ok() {
        let _ = std::fs::remove_file(old_marker_path(exe));
    }
}

/// The new copy reached a healthy start (chrome handshake):
/// the update works, so the pending journal and the previous
/// exe can go. The blocked-version memory is kept. A
/// managed copy settles the record in the data folder
/// only — the previous-exe copy beside a managed exe is
/// never deleted by Pico.
pub fn confirm_healthy() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    // The marked .old is deleted only when a journal existed,
    // bound to this exe, still pending confirmation, and
    // this copy is running the journal's to-version. A
    // missing, corrupt or other-copy journal proves nothing
    // about this exe, and neither does a healthy start of
    // the old version after a swap that never landed, so
    // the .old is never touched.
    // Serialize with the launch gate / clean-exit writer
    // and re-read under the lock (mirroring
    // `note_clean_exit`): acting on a stale read could
    // clear a journal another copy just rewrote, or
    // delete the `.old` a fresh pending record protects.
    // No lock, no confirmation — the next healthy start
    // retries.
    let Some(_lock) = acquire_lock() else {
        return;
    };
    let JournalRead::Present(mut journal) = read_journal_state() else {
        return;
    };
    if classify_exe(&exe).managed() {
        // The launch gate settles a managed copy's own
        // pending record before Ready; one that appeared
        // since (another copy, a portable era) settles
        // here the same way — record only, `.old` and
        // its marker untouched, whatever the version.
        if journal.pending
            && pico_core::core::update::paths_equal(&journal.exe_path, &exe.to_string_lossy())
        {
            let settled = journal.settled(current_version());
            if settled.blocked_version.is_empty() {
                clear_journal();
            } else {
                let _ = write_journal(&settled);
            }
            crate::log::info(
                "update: managed install — pending update record settled on healthy start without deleting the previous-exe copy",
            );
        }
        return;
    }
    if !confirm_may_delete_old(Some(&journal), &exe.to_string_lossy(), current_version()) {
        return;
    }
    journal.pending = false;
    journal.confirmed = true;
    journal.attempts = 0;
    journal.last_attempt_ms = 0;
    // Cleanup only after the journal transition landed
    // (see ClearAndRun): a failed clear/write leaves the
    // pending record on disk, and its rollback copy must
    // stay with it.
    let journal_done = if journal.blocked_version.is_empty() {
        clear_journal()
    } else {
        write_journal(&journal).is_ok()
    };
    if journal_done {
        cleanup_old(&exe);
    }
}

/// This copy is exiting cleanly on request. A clean exit
/// before Ready (quick open/close) is not a failed start,
/// so counted attempts reset; the journal stays pending
/// and the `.old` copy stays — only Ready confirms.
/// No-op when nothing is pending for this exe/version, or
/// when another copy holds the update lock (it is already
/// handling the journal; the next clean exit retries).
/// Call from the app's one clean-exit flush.
pub fn note_clean_exit() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    // Managed copies never count attempts, so there is
    // nothing to reset; the launch gate settled the
    // record already.
    if classify_exe(&exe).managed() {
        return;
    }
    let Some(_lock) = acquire_lock() else {
        return;
    };
    let Some(mut journal) = read_journal() else {
        return;
    };
    if !clean_exit_resets_attempts(Some(&journal), &exe.to_string_lossy(), current_version()) {
        return;
    }
    journal.attempts = 0;
    journal.last_attempt_ms = 0;
    let _ = write_journal(&journal);
}

/// Unproven-start attempts recorded for this exe, for
/// diagnostics. Zero when nothing is pending for the
/// running version.
pub fn pending_attempts() -> u32 {
    let Ok(exe) = std::env::current_exe() else {
        return 0;
    };
    read_journal()
        .filter(|j| {
            j.pending
                && j.applies_to(&exe.to_string_lossy())
                && versions_equal(current_version(), &j.to_version)
        })
        .map(|j| j.attempts)
        .unwrap_or(0)
}

/// Spawn the freshly installed (or restored) exe. A
/// managed exe is never relaunched as an update: the
/// swap that would justify it cannot have happened.
pub fn relaunch(exe: &Path) -> Result<(), String> {
    if let Some(why) = self_update_block_reason(exe) {
        return Err(why);
    }
    std::process::Command::new(exe)
        .arg(UPDATED_ARG)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("could not reopen Pico: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_error_echoes_only_numeric_retry_after() {
        assert!(status_error(429, Some("60")).contains("about 60 seconds"));
        let hostile = status_error(429, Some("60 seconds\r\nforged log line"));
        assert!(!hostile.contains("forged"), "{hostile}");
        assert!(hostile.contains("try again later"), "{hostile}");
        assert!(status_error(403, None).contains("try again later"));
        assert_eq!(status_error(404, None), "no GitHub release found yet");
    }

    #[test]
    fn free_suffixed_path_probes_past_preexisting_user_files() {
        let dir = std::env::temp_dir().join(format!("pico-updater-free-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let exe = dir.join("Pico.exe");
        // Free plain names come back as-is.
        assert_eq!(free_suffixed_path(&exe, ".new"), dir.join("Pico.exe.new"));
        assert_eq!(
            free_suffixed_path(&exe, ".restore"),
            dir.join("Pico.exe.restore")
        );
        // Pre-existing user files at .new / .new2 /
        // .restore push the probe to the next free name,
        // and the user's bytes are untouched.
        std::fs::write(dir.join("Pico.exe.new"), b"user new").expect("user .new");
        std::fs::write(dir.join("Pico.exe.new2"), b"user new2").expect("user .new2");
        std::fs::write(dir.join("Pico.exe.restore"), b"user restore").expect("user .restore");
        assert_eq!(free_suffixed_path(&exe, ".new"), dir.join("Pico.exe.new3"));
        assert_eq!(
            free_suffixed_path(&exe, ".restore"),
            dir.join("Pico.exe.restore2")
        );
        assert_eq!(
            std::fs::read(dir.join("Pico.exe.new")).expect("read back"),
            b"user new"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prepare_staging_keeps_this_processs_staged_exe() {
        let dir = std::env::temp_dir().join(format!("pico-updater-staging-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("staging dir");
        let staged = dir.join(format!("Pico-new-{}-0.exe", std::process::id()));
        std::fs::write(&staged, b"staged").expect("staged exe");
        // A leftover probe from a crashed run with this pid.
        std::fs::write(
            dir.join(format!(".write-probe-{}", std::process::id())),
            b"leftover",
        )
        .expect("probe leftover");
        prepare_staging_dir(&dir).expect("writable staging dir");
        assert!(staged.exists(), "own staged exe survives prepare");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prepare_staging_sweeps_only_foreign_abandoned_exes() {
        let dir =
            std::env::temp_dir().join(format!("pico-updater-staging-sweep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("staging dir");
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(25 * 60 * 60);
        let age = |p: &Path| {
            std::fs::File::options()
                .write(true)
                .open(p)
                .expect("open for aging")
                .set_modified(old)
                .expect("age file");
        };
        // This process's staged exe, awaiting its install
        // click for over a day: still ours, never swept.
        let own = dir.join(format!("Pico-new-{}-0.exe", std::process::id()));
        std::fs::write(&own, b"staged").expect("own staged");
        age(&own);
        // Another process's abandoned staged exe: swept.
        let foreign = dir.join("Pico-new-424242-0.exe");
        std::fs::write(&foreign, b"staged").expect("foreign staged");
        age(&foreign);
        // A fresh foreign staged exe may be about to
        // install: kept.
        let fresh = dir.join("Pico-new-424243-0.exe");
        std::fs::write(&fresh, b"staged").expect("fresh staged");
        prepare_staging_dir(&dir).expect("writable staging dir");
        assert!(own.exists(), "own staged exe survives however old");
        assert!(!foreign.exists(), "foreign abandoned exe is swept");
        assert!(fresh.exists(), "fresh foreign staged exe is kept");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
