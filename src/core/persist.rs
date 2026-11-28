//! The shared final step of Pico's one write discipline
//! (revamp 03/09, G1+G2): every Pico-owned store is
//! serialized to a per-process temp sibling, fsynced, and
//! then REPLACED over its destination through this helper
//! — never through a bare `std::fs::rename`.
//!
//! Why not `std::fs::rename`: on Windows it is
//! `MoveFileEx` with `MOVEFILE_REPLACE_EXISTING` only
//! (Rust std docs), so the rename is atomic for observers
//! but carries no durability promise for the directory-
//! entry change itself — after a power loss an
//! acknowledged save could silently roll back to the
//! previous generation. `MOVEFILE_WRITE_THROUGH`
//! (Microsoft Learn, MoveFileExW: "The function does not
//! return until the file is actually moved on the disk")
//! is the documented durable form, and this helper passes
//! it on Windows. Non-Windows keeps `std::fs::rename`
//! (POSIX rename over a same-directory temp is the
//! platform's atomic replace; the temp's fsync already
//! happened in the caller).
//!
//! Why the retry: the field-proven write-through
//! replace reference for this exact temp+replace
//! pattern retries its Windows replace 5 times at
//! 100 ms intervals because the close→replace race with
//! third-party software (AV scanners opening the file in
//! the window) "gets hit on a regular basis on some
//! systems" (bug 1099284). Pico adopts the same
//! constants: up to [`REPLACE_ATTEMPTS`] attempts,
//! [`REPLACE_PAUSE_MS`] apart, and ONLY on the transient
//! error shapes (access denied / sharing / lock
//! violations); any other failure returns at once.

use std::path::Path;

/// Total replace attempts (the write-through replace
/// constants: `kReplaceRetries` shape — the initial
/// attempt plus retries bounded by this count).
pub const REPLACE_ATTEMPTS: u32 = 5;
/// Pause between replace attempts, in milliseconds
/// (the reference `kReplacePauseInterval`).
pub const REPLACE_PAUSE_MS: u64 = 100;

/// Is this replace failure the transient kind a retry can
/// outwait — a third-party opener holding the destination
/// or the temp (access denied, sharing violation, lock
/// violation)? Windows error codes 5 / 32 / 33, plus the
/// platform-neutral `PermissionDenied` kind. Anything
/// else (not found, invalid path, disk full) is not a
/// race and retrying it only delays the caller's error.
pub fn is_transient_replace_error(e: &std::io::Error) -> bool {
    if e.kind() == std::io::ErrorKind::PermissionDenied {
        return true;
    }
    matches!(e.raw_os_error(), Some(5) | Some(32) | Some(33))
}

/// Run `attempt` until it succeeds, retrying ONLY
/// transient replace errors, at most [`REPLACE_ATTEMPTS`]
/// total attempts with [`REPLACE_PAUSE_MS`] between them.
/// Split from [`durable_replace`] so the retry policy is
/// testable without a fault-injecting filesystem.
pub fn replace_with_retry<F>(mut attempt: F) -> std::io::Result<()>
where
    F: FnMut() -> std::io::Result<()>,
{
    let mut tries = 0;
    loop {
        tries += 1;
        match attempt() {
            Ok(()) => return Ok(()),
            Err(e) => {
                if tries >= REPLACE_ATTEMPTS || !is_transient_replace_error(&e) {
                    return Err(e);
                }
                std::thread::sleep(std::time::Duration::from_millis(REPLACE_PAUSE_MS));
            }
        }
    }
}

/// Replace `dest` with the (already fsynced) temp file at
/// `tmp`, durably on Windows and with the bounded retry
/// above. On success `tmp` no longer exists (it IS
/// `dest`); on failure `tmp` is left exactly where it was
/// — what the caller does with a leftover temp is the
/// caller's own discipline (the nav/state loaders promote
/// a complete temp; the migration copy deletes its own).
pub fn durable_replace(tmp: &Path, dest: &Path) -> std::io::Result<()> {
    replace_with_retry(|| replace_once(tmp, dest))
}

/// Rename `from` to `to` durably (REMASTER 04-F3): the
/// same write-through move as [`durable_replace`], named
/// for the call sites that rename a REAL file rather than
/// publish a temp — the download manager's `.part` →
/// final rename, where the destination name was claimed
/// free by the caller's dedupe pass immediately before,
/// so the replace flag in the shared move never actually
/// overwrites anything; it only keeps the one durable
/// move implementation.
pub fn durable_rename(from: &Path, to: &Path) -> std::io::Result<()> {
    durable_replace(from, to)
}

#[cfg(windows)]
fn replace_once(tmp: &Path, dest: &Path) -> std::io::Result<()> {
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
    let tmp_w = wide(tmp);
    let dest_w = wide(dest);
    // SAFETY: both buffers are NUL-terminated wide strings
    // that outlive the call; the flags are the documented
    // replace + write-through pair. A zero return is the
    // platform's failure report and is converted from the
    // thread's last-error code, never unwrapped.
    let ok = unsafe {
        MoveFileExW(
            tmp_w.as_ptr(),
            dest_w.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if ok != 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(not(windows))]
fn replace_once(tmp: &Path, dest: &Path) -> std::io::Result<()> {
    std::fs::rename(tmp, dest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn transient_classification_matches_the_av_race_shapes() {
        assert!(is_transient_replace_error(
            &std::io::Error::from_raw_os_error(5)
        ));
        assert!(is_transient_replace_error(
            &std::io::Error::from_raw_os_error(32)
        ));
        assert!(is_transient_replace_error(
            &std::io::Error::from_raw_os_error(33)
        ));
        assert!(!is_transient_replace_error(
            &std::io::Error::from_raw_os_error(2)
        ));
        assert!(!is_transient_replace_error(&std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "gone"
        )));
    }

    #[test]
    fn retry_outwaits_transient_failures_and_stops_on_real_ones() {
        let calls = Cell::new(0u32);
        let ok = replace_with_retry(|| {
            calls.set(calls.get() + 1);
            if calls.get() < 3 {
                Err(std::io::Error::from_raw_os_error(32))
            } else {
                Ok(())
            }
        });
        assert!(ok.is_ok(), "two transient failures then success");
        assert_eq!(calls.get(), 3);

        let calls = Cell::new(0u32);
        let err = replace_with_retry(|| {
            calls.set(calls.get() + 1);
            Err(std::io::Error::from_raw_os_error(2))
        });
        assert!(err.is_err());
        assert_eq!(calls.get(), 1, "a non-transient failure is not retried");

        let calls = Cell::new(0u32);
        let err = replace_with_retry(|| {
            calls.set(calls.get() + 1);
            Err(std::io::Error::from_raw_os_error(5))
        });
        assert!(err.is_err());
        assert_eq!(
            calls.get(),
            REPLACE_ATTEMPTS,
            "transient failures are bounded by the attempt cap"
        );
    }

    #[test]
    fn durable_replace_moves_the_temp_over_the_destination() {
        let dir = std::env::temp_dir().join(format!("pico-persist-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("store.json");
        let tmp = dir.join("store.json.1.tmp");
        std::fs::write(&dest, "old").unwrap();
        std::fs::write(&tmp, "new").unwrap();
        durable_replace(&tmp, &dest).unwrap();
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), "new");
        assert!(!tmp.exists(), "the temp became the destination");
        // First-ever save: no destination to replace.
        let dest2 = dir.join("fresh.json");
        let tmp2 = dir.join("fresh.json.1.tmp");
        std::fs::write(&tmp2, "born").unwrap();
        durable_replace(&tmp2, &dest2).unwrap();
        assert_eq!(std::fs::read_to_string(&dest2).unwrap(), "born");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
