//! Tiny structured log at `<data dir>\pico.log` — Pico's data
//! directory: `%LOCALAPPDATA%\Pico` since 0.41.0 (the v27
//! beside-exe `data\` home is migrated into it on the first
//! 0.41 run, legacy log included; see core::state).
//!
//! Diagnostics only — nothing leaves the machine. One line per
//! event: `[<unix-ms>] <message>`. The file is rotated at
//! startup when it exceeds 1 MiB **and** mid-session when the
//! running total crosses the same cap (checking only
//! at startup let one long session grow it without bound).
//! Rotation drops our own handle BEFORE removing the file:
//! Windows cannot delete an open file, so the order is the
//! feature. All writes are best-effort: logging must never
//! crash or block the app.
//!
//! Anything URL-shaped must pass through
//! `pico_core::core::redact::redact_url` before it is formatted
//! into a message: query strings and fragments never
//! reach this file. Control characters are stripped here as a
//! second wall.

use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

const MAX_BYTES: u64 = 1024 * 1024;

struct LogState {
    file: Option<std::fs::File>,
    written: u64,
    /// Perf (Lane D, F8): the on-disk length reconciliation
    /// below used to stat the file on EVERY line. It now
    /// runs at most once per second and at least every 64
    /// lines, whichever comes first; between reconciles the
    /// process's own `written` accounting rules, so the
    /// 1 MiB cap is approximate within that window (it was
    /// already documented as approximate across processes).
    lines_since_reconcile: u32,
    last_reconcile: std::time::Instant,
}

static LOG: Mutex<Option<LogState>> = Mutex::new(None);

pub fn log_path() -> PathBuf {
    pico_core::core::state::pico_dir().join("pico.log")
}

fn open_log_file() -> Option<std::fs::File> {
    let path = log_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .ok()
}

/// Open (creating if needed) the log file. Rotates by deletion
/// when oversized. Call once, early.
pub fn init() {
    let path = log_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut existing_len = 0u64;
    if let Ok(meta) = std::fs::metadata(&path) {
        existing_len = meta.len();
        if existing_len > MAX_BYTES {
            // The byte counter may only be
            // zeroed when the file is actually GONE (the remove
            // succeeded, or a re-stat finds nothing). Through
            // 0.30 a failed remove still zeroed it, leaving the
            // 1 MiB cap unenforced exactly when deletes kept
            // failing.
            let removed = std::fs::remove_file(&path).is_ok() || std::fs::metadata(&path).is_err();
            if removed {
                existing_len = 0;
            }
        }
    }
    if let Ok(mut guard) = LOG.lock() {
        *guard = Some(LogState {
            file: open_log_file(),
            written: existing_len,
            lines_since_reconcile: 0,
            last_reconcile: std::time::Instant::now(),
        });
    }
}

// Wall-clock unix milliseconds for the line prefix: the
// shared core helper (`pico_core::core::now_ms`), cast to
// the u128 this module's original helper returned.

// Make a message safe to store in a plain-text log a human may
// later open in a terminal: strip every control character
/// (ANSI escapes, CR/LF smuggling, NULs — log lines carry
/// attacker-shaped strings like page titles) and cap the line
/// length so a hostile value cannot bloat the file one line at
/// a time.
fn sanitize(msg: &str) -> String {
    const MAX_CHARS: usize = 4096;
    let mut out = String::with_capacity(msg.len().min(MAX_CHARS));
    // Perf (Lane D, F8): single pass with an inline counter —
    // the old shape scanned the message a second time with
    // `chars().count()` just to decide on the truncation
    // marker. The verdict is identical: the first MAX_CHARS
    // chars are kept (cleaned), and the marker is appended
    // iff the message held more than MAX_CHARS chars.
    let mut count = 0usize;
    for c in msg.chars() {
        count += 1;
        if count > MAX_CHARS {
            continue;
        }
        // Cc controls are not the whole
        // story — U+2028/U+2029 and the bidi/zero-width format
        // characters pass is_control() and forge log lines
        // visually; the shared helper in core::redact names
        // them and both cleaners strip them.
        if c.is_control() || pico_core::core::redact::is_invisible_format(c) {
            out.push(' ');
        } else {
            out.push(c);
        }
    }
    if count > MAX_CHARS {
        out.push_str("\u{2026}[truncated]");
    }
    out
}

pub fn write_line(msg: &str) {
    if let Ok(mut guard) = LOG.lock() {
        if let Some(state) = guard.as_mut() {
            // Mid-session rotation: if this session has pushed
            // the file past the cap, start over with a fresh
            // file (handle dropped first — see module doc).
            // REMASTER 04-F8: `written` is this process's own
            // accounting, but the file is shared — a second
            // process appends to the same file, so at
            // rotation-check time the counter is reconciled
            // with the actual on-disk length (the larger of
            // the two), and two processes together respect
            // the cap approximately instead of each enforcing
            // it against a different total.
            // Perf (Lane D, F8): the reconcile stat now runs
            // at most once per second (and at least every 64
            // lines), not once per line.
            state.lines_since_reconcile += 1;
            if state.lines_since_reconcile >= 64
                || state.last_reconcile.elapsed() >= std::time::Duration::from_secs(1)
            {
                state.lines_since_reconcile = 0;
                state.last_reconcile = std::time::Instant::now();
                if let Ok(meta) = std::fs::metadata(log_path()) {
                    state.written = state.written.max(meta.len());
                }
            }
            if state.written > MAX_BYTES {
                state.file = None;
                // Only a confirmed removal
                // resets the counter; otherwise it stays over
                // the cap and the next line retries the
                // rotation instead of appending to an already
                // oversized file under a zeroed counter.
                let path = log_path();
                let removed =
                    std::fs::remove_file(&path).is_ok() || std::fs::metadata(&path).is_err();
                state.file = open_log_file();
                if removed {
                    state.written = 0;
                }
            }
            // A failed open (at init or in
            // rotation) used to leave file=None for the whole
            // session — every later line silently dropped,
            // exactly when diagnostics mattered. Retry the open
            // on each write while there is no handle.
            if state.file.is_none() {
                state.file = open_log_file();
            }
            if let Some(file) = state.file.as_mut() {
                let line = format!(
                    "[{}] {}\n",
                    u128::from(pico_core::core::now_ms()),
                    sanitize(msg)
                );
                state.written += line.len() as u64;
                let _ = file.write_all(line.as_bytes());
                let _ = file.flush();
            }
        }
    }
}

pub fn info(msg: &str) {
    write_line(msg);
}

pub fn error(msg: &str) {
    write_line(&format!("ERROR {msg}"));
}

/// Install a panic hook that records panics in the log before
/// the default hook prints them (release builds use
/// `panic = "abort"`, but the hook still runs first).
pub fn install_panic_hook() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let loc = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "?".to_string());
        let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
            s.to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "unknown payload".to_string()
        };
        write_line(&format!("PANIC at {loc}: {payload}"));
        default_hook(info);
    }));
}
