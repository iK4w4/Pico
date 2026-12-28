//! Session snapshot: the open tabs, saved atomically so a crash
//! or restart can restore them. URLs pass the same secret
//! screening as history before they are written.
//!
//! The snapshot is one small JSON file (`session.json`) beside
//! `state.json` in the data directory. It records only what a
//! restore needs — each tab's URL, strip title and pinned flag,
//! plus which tab is active and when the snapshot is taken. A
//! clean exit and a crash restore the same way: this module
//! persists honestly and leaves any restore notice to the shell.
//!
//! Screening runs on every path that touches the file, never
//! just the polite one: [`screened_snapshot`] drops tabs whose
//! URL must not persist, [`save_session`] re-screens whatever
//! snapshot it is handed before serializing (so a hand-built
//! snapshot cannot write a secret URL either), and
//! [`load_session`] re-screens what it reads (so a hand-edited
//! `session.json` cannot resurrect a secret URL or ten thousand
//! tabs). The URL rules mirror the nav store's recordable rule
//! (`core::navstore::is_recordable_url`) with one deliberate
//! difference: the length cap is the session cap
//! ([`MAX_SESSION_URL_CHARS`]), not the shorter history cap —
//! a long-but-legitimate page URL is worth restoring even when
//! it is too long to keep as a history entry.
//!
//! Two Pico processes share one file with last-writer-wins
//! semantics: each save replaces the whole snapshot, and the
//! per-process temp sibling plus the durable replace in
//! `core::persist` mean a reader only ever sees a complete
//! generation, never a torn one. Session state is a convenience
//! record, not a merged store, so no tombstone/merge machinery
//! applies here.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Hard cap on restored tabs. Mirrors the shell's tab cap: a
/// snapshot never holds more tabs than the strip can open.
pub const MAX_TABS: usize = 30;
/// Hard cap on a persisted tab URL's length, in chars. Longer
/// URLs are dropped, not truncated — a truncated URL is a
/// different page.
pub const MAX_SESSION_URL_CHARS: usize = 8192;
/// Hard cap on a persisted tab title's length, in chars.
pub const MAX_SESSION_TITLE_CHARS: usize = 512;
/// Largest session file we will even read. [`MAX_TABS`] tabs at
/// the field caps above fit comfortably under this; a bigger
/// file is a hand-grown anomaly, not data.
pub const MAX_SESSION_BYTES: u64 = 1024 * 1024;
/// Schema version written to `session.json`. Readers accept any
/// version best-effort: every field is serde-defaulted and
/// independently re-screened before use, so a file from a newer
/// or older build still restores what it safely can.
pub const SESSION_SCHEMA_VERSION: u32 = 1;

/// One open tab, as recorded for restore.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionTab {
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub pinned: bool,
}

/// The whole open-tab snapshot. `active` indexes into `tabs`
/// (0 when `tabs` is empty); `saved_ms` is the wall-clock
/// millisecond stamp the caller supplies at save time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSnapshot {
    pub tabs: Vec<SessionTab>,
    pub active: usize,
    pub saved_ms: u64,
}

/// The on-disk shape. Kept separate from [`SessionSnapshot`] so
/// the version field lives in the file, not in the API the
/// shell builds against. Unknown fields are ignored and every
/// known field defaults, so future fields break neither old
/// readers nor new ones.
#[derive(Debug, Serialize, Deserialize)]
struct SessionFile {
    #[serde(default = "default_version")]
    v: u32,
    #[serde(default)]
    saved_ms: u64,
    #[serde(default)]
    active: usize,
    #[serde(default)]
    tabs: Vec<SessionTab>,
}

fn default_version() -> u32 {
    SESSION_SCHEMA_VERSION
}

/// `session.json` in the data directory, beside `state.json` —
/// derived from the same resolved home as every other store,
/// so the snapshot can never split from the rest of Pico's
/// data mid-run.
pub fn session_path() -> PathBuf {
    super::state::pico_dir().join("session.json")
}

/// The URL a tab may persist under, or `None` when the tab is
/// dropped from the snapshot entirely. The rules, in order:
///
/// - Empty, overlong ([`MAX_SESSION_URL_CHARS`]), or carrying
///   control / whitespace / invisible-format characters: drop.
/// - Internal pages: only the start page restores (canonical
///   `pico://start`, its trailing-slash spelling, and the folded
///   `https://pico.start/` form all record as `pico://start`).
///   History, downloads, chrome and every other `pico://` page
///   drop — they are views onto Pico's own stores, reopenable
///   from the shell, not pages worth resurrecting.
/// - Credentialed URLs (userinfo) and secret-bearing URLs
///   (`core::tabcmd::has_persisted_secret`, query and fragment)
///   drop whole: the secret never reaches the file.
/// - What remains must be a real web URL
///   (`core::addr::web_origin`) or a `file://` URL naming a
///   local path (`core::addr::file_url_to_path` refuses remote
///   authorities and UNC shapes). Every other scheme drops.
fn screened_url(url: &str) -> Option<String> {
    if url.is_empty() {
        return None;
    }
    // One scan for both refusals (the length cap and the
    // bad-character set), stopping at the cap: this runs
    // per tab on every session save.
    let mut chars = 0usize;
    for c in url.chars() {
        chars += 1;
        if chars > MAX_SESSION_URL_CHARS
            || c.is_control()
            || c.is_whitespace()
            || super::redact::is_invisible_format(c)
        {
            return None;
        }
    }
    // Fold wry's https://pico.* spelling back to the canonical
    // pico:// form first, so no internal page slips past the
    // scheme rules below wearing a web costume — and so a
    // folded start tab still restores as a start tab.
    let folded = super::addr::normalize_pico_url(url);
    if folded.starts_with("pico://") {
        if folded == super::addr::START_URL
            || folded.strip_suffix('/') == Some(super::addr::START_URL)
        {
            return Some(super::addr::START_URL.to_string());
        }
        return None;
    }
    if super::ipc::url_has_userinfo(url) {
        return None;
    }
    if super::tabcmd::has_persisted_secret(url) {
        return None;
    }
    if super::addr::web_origin(url).is_some() {
        return Some(url.to_string());
    }
    if url
        .as_bytes()
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"file://"))
        && super::addr::file_url_to_path(url).is_some()
    {
        return Some(url.to_string());
    }
    None
}

/// A title safe to persist: control characters stripped,
/// trimmed, capped at [`MAX_SESSION_TITLE_CHARS`] chars on a
/// char boundary.
fn screened_title(raw: &str) -> String {
    let mut out: String = raw
        .chars()
        .filter(|c| !c.is_control() && !super::redact::is_invisible_format(*c))
        .take(MAX_SESSION_TITLE_CHARS)
        .collect();
    // Trim in place instead of collecting a second String:
    // the common title needs no trim at all.
    let trimmed = out.trim();
    if trimmed.len() != out.len() {
        let start = trimmed.as_ptr() as usize - out.as_ptr() as usize;
        let end = start + trimmed.len();
        out.drain(..start);
        out.truncate(end - start);
    }
    out
}

/// Build a snapshot from the shell's `(url, title, pinned)`
/// triples, dropping every tab whose URL must not persist (see
/// `screened_url`), capping the strip at [`MAX_TABS`] and each
/// title at [`MAX_SESSION_TITLE_CHARS`] chars.
///
/// `active` indexes into the INPUT triples. It is remapped to
/// the same tab's position among the survivors; when the
/// active tab itself is dropped (or falls past the tab cap),
/// the nearest surviving tab before it becomes active, clamped
/// into range. When every tab drops, the snapshot is empty
/// with `active` 0 and the caller opens a start tab.
pub fn screened_snapshot(
    tabs: &[(String, String, bool)],
    active: usize,
    saved_ms: u64,
) -> SessionSnapshot {
    let mut kept: Vec<SessionTab> = Vec::new();
    // Survivors strictly before the input's active index, and
    // the kept position of the active tab itself when it
    // survives inside the cap. Together they place the active
    // marker after drops and capping shift every index.
    let mut kept_before_active = 0usize;
    let mut active_kept_at: Option<usize> = None;
    for (i, (url, title, pinned)) in tabs.iter().enumerate() {
        if kept.len() >= MAX_TABS {
            break;
        }
        let Some(url) = screened_url(url) else {
            continue;
        };
        if i < active {
            kept_before_active += 1;
        }
        if i == active {
            active_kept_at = Some(kept.len());
        }
        kept.push(SessionTab {
            url,
            title: screened_title(title),
            pinned: *pinned,
        });
    }
    let active = if kept.is_empty() {
        0
    } else if let Some(at) = active_kept_at {
        at
    } else {
        // The active tab dropped or never existed in range:
        // land on the last survivor before it, or the first
        // tab when there is none.
        kept_before_active.saturating_sub(1).min(kept.len() - 1)
    };
    SessionSnapshot {
        tabs: kept,
        active,
        saved_ms,
    }
}

/// Write the snapshot as JSON through the one write discipline:
/// serialize to a per-process temp sibling, fsync, then publish
/// through `core::persist::durable_replace` — a crash mid-save
/// leaves the previous generation (or a complete temp) behind,
/// never a torn file.
///
/// The snapshot is re-screened before serializing, so no
/// caller — present or future — can write a secret-bearing,
/// credentialed or internal URL by handing this function a
/// hand-built value. Screening precedes serialization, always.
pub fn save_session(path: &Path, snapshot: &SessionSnapshot) -> std::io::Result<()> {
    let triples: Vec<(String, String, bool)> = snapshot
        .tabs
        .iter()
        .map(|t| (t.url.clone(), t.title.clone(), t.pinned))
        .collect();
    let screened = screened_snapshot(&triples, snapshot.active, snapshot.saved_ms);
    let file = SessionFile {
        v: SESSION_SCHEMA_VERSION,
        saved_ms: screened.saved_ms,
        active: screened.active,
        tabs: screened.tabs,
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let name = path.file_name().map_or_else(
        || "session.json".to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    let tmp = path.with_file_name(format!("{name}.{}.tmp", std::process::id()));
    let text = serde_json::to_string_pretty(&file)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    {
        use std::io::Write;
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
    }
    super::migrate::clear_readonly(path);
    super::persist::durable_replace(&tmp, path)
}

/// Read one snapshot file and re-screen it. `None` when the
/// file is missing, unreadable, oversized
/// ([`MAX_SESSION_BYTES`], gated on metadata before any read),
/// or not parseable JSON.
fn load_one(path: &Path) -> Option<SessionSnapshot> {
    match std::fs::metadata(path) {
        Ok(meta) if meta.len() > MAX_SESSION_BYTES => return None,
        Ok(_) => {}
        Err(_) => return None,
    }
    // Bounded read: the metadata gate above is a snapshot;
    // a file that grows (or is swapped) between it and the
    // read must not land in memory whole.
    let text = {
        use std::io::Read;
        let file = std::fs::File::open(path).ok()?;
        let mut bytes = Vec::new();
        file.take(MAX_SESSION_BYTES + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        if bytes.len() as u64 > MAX_SESSION_BYTES {
            return None;
        }
        String::from_utf8(bytes).ok()?
    };
    let file: SessionFile = serde_json::from_str(&text).ok()?;
    // Any schema version loads best-effort (see
    // SESSION_SCHEMA_VERSION); the field is read so a future
    // reader has the seam, then deliberately not gated on.
    let _ = file.v;
    let triples: Vec<(String, String, bool)> = file
        .tabs
        .into_iter()
        .map(|t| (t.url, t.title, t.pinned))
        .collect();
    Some(screened_snapshot(&triples, file.active, file.saved_ms))
}

/// Complete temp siblings of `path` (`<name>.<pid>.tmp`, the
/// exact shape [`save_session`] writes), newest first. The
/// middle must be all digits, so a hand-placed
/// `session.json.bak.tmp` is never mistaken for a save temp.
fn temp_siblings(path: &Path) -> Vec<PathBuf> {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Vec::new();
    };
    let prefix = format!("{}.", name.to_string_lossy());
    let mut out: Vec<PathBuf> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(parent) {
        for entry in entries.flatten() {
            let en = entry.file_name();
            let en = en.to_string_lossy();
            let Some(mid) = en
                .strip_prefix(&prefix)
                .and_then(|rest| rest.strip_suffix(".tmp"))
            else {
                continue;
            };
            if !mid.is_empty() && mid.bytes().all(|b| b.is_ascii_digit()) {
                out.push(entry.path());
            }
        }
    }
    out.sort_by_key(|p| {
        std::fs::metadata(p)
            .and_then(|m| m.modified())
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH)
    });
    out.reverse();
    out
}

/// Read and re-screen a snapshot. A parseable main file always
/// wins, even when screening drops every tab: the empty
/// snapshot tells the caller the file existed and the strip
/// restores as a fresh start tab, and a stale temp must never
/// resurrect tabs the user closed.
///
/// When the main file is missing, unreadable, oversized or
/// corrupt, the newest complete temp sibling is recovered
/// instead — a crash or power cut between the temp fsync and
/// the durable replace (or damage to the main file itself)
/// no longer loses the open tabs, the same recovery the
/// state and nav stores already have. Torn or oversized
/// temps are skipped for the next older complete one. The
/// corrupt main file is left on disk untouched for
/// inspection; the next save replaces it. `None` only when
/// neither the main file nor any temp yields a snapshot.
/// Loaded tabs pass the exact rules [`screened_snapshot`]
/// applies, so a hand-edited file cannot resurrect a secret
/// URL, an internal page, or more than [`MAX_TABS`] tabs.
pub fn load_session(path: &Path) -> Option<SessionSnapshot> {
    if let Some(snap) = load_one(path) {
        return Some(snap);
    }
    temp_siblings(path).iter().find_map(|tmp| load_one(tmp))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pico-session-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn triple(url: &str) -> (String, String, bool) {
        (url.to_string(), "Title".to_string(), false)
    }

    fn urls(snap: &SessionSnapshot) -> Vec<&str> {
        snap.tabs.iter().map(|t| t.url.as_str()).collect()
    }

    #[test]
    fn round_trip_save_load_preserves_tabs_active_and_stamp() {
        let dir = scratch("roundtrip");
        let path = dir.join("session.json");
        let snap = screened_snapshot(
            &[
                ("https://example.com/".into(), "Example".into(), true),
                ("https://example.org/a?b=1".into(), "Org".into(), false),
                ("pico://start".into(), "Start".into(), false),
            ],
            1,
            1_700_000_000_000,
        );
        save_session(&path, &snap).unwrap();
        let loaded = load_session(&path).expect("saved snapshot loads");
        assert_eq!(loaded, snap);
        assert_eq!(loaded.active, 1);
        assert_eq!(loaded.saved_ms, 1_700_000_000_000);
        assert!(loaded.tabs[0].pinned, "pinned flag survives");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"v\": 1"), "schema version is written");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn session_path_sits_beside_state_json() {
        let session = session_path();
        assert_eq!(
            session
                .file_name()
                .map(|n| n.to_string_lossy().into_owned()),
            Some("session.json".to_string())
        );
        assert_eq!(
            session.parent(),
            super::super::state::state_path().parent(),
            "session and state share the data directory"
        );
    }

    #[test]
    fn secret_bearing_urls_drop_in_every_spelling() {
        let snap = screened_snapshot(
            &[
                triple("https://example.com/cb?access_token=abc"),
                triple("https://example.com/cb?accessToken=abc"),
                triple("https://example.com/dl?X-Amz-Signature=abc&X-Amz-Expires=60"),
                triple("https://example.com/dl?X-Goog-Signature=abc"),
                triple("https://example.com/?api_key=abc"),
                triple("https://example.com/app#access_token=abc"),
                triple("https://example.com/?country_code=US"),
                triple("https://example.com/plain"),
            ],
            0,
            1,
        );
        assert_eq!(
            urls(&snap),
            [
                "https://example.com/?country_code=US",
                "https://example.com/plain"
            ],
            "true secrets drop, benign params survive"
        );
    }

    #[test]
    fn credentialed_and_non_web_urls_drop() {
        let snap = screened_snapshot(
            &[
                triple("https://user:pass@example.com/"),
                triple("https://user@example.com/"),
                triple("javascript:alert(1)"),
                triple("data:text/html,hi"),
                triple("about:blank"),
                triple("ftp://example.com/file"),
                triple(""),
                triple("https://example.com/ok"),
            ],
            0,
            1,
        );
        assert_eq!(urls(&snap), ["https://example.com/ok"]);
    }

    #[test]
    fn internal_pages_drop_except_start_which_canonicalizes() {
        let snap = screened_snapshot(
            &[
                triple("pico://history"),
                triple("pico://downloads"),
                triple("pico://chrome"),
                triple("https://pico.history/"),
                triple("https://pico.downloads/"),
                triple("pico://start"),
                triple("pico://start/"),
                triple("https://pico.start/"),
            ],
            5,
            1,
        );
        assert_eq!(
            urls(&snap),
            ["pico://start", "pico://start", "pico://start"],
            "only start tabs restore, in canonical spelling"
        );
        assert_eq!(snap.active, 0, "active remaps to its surviving tab");
    }

    #[test]
    fn file_urls_keep_local_paths_only() {
        let snap = screened_snapshot(
            &[
                triple("file:///C:/docs/page.html"),
                triple("file://server/share/page.html"),
                triple("file:////server/share/page.html"),
            ],
            0,
            1,
        );
        assert_eq!(urls(&snap), ["file:///C:/docs/page.html"]);
    }

    #[test]
    fn overlong_and_control_character_urls_drop() {
        let long = format!("https://example.com/{}", "a".repeat(MAX_SESSION_URL_CHARS));
        let at_cap = format!(
            "https://example.com/{}",
            "a".repeat(MAX_SESSION_URL_CHARS - "https://example.com/".len())
        );
        let snap = screened_snapshot(
            &[
                triple(&long),
                triple(&at_cap),
                triple("https://example.com/\u{7}bell"),
                triple("https://example.com/has space"),
                triple("https://example.com/\u{feff}invisible"),
            ],
            0,
            1,
        );
        assert_eq!(urls(&snap), [at_cap.as_str()], "at-cap keeps, rest drop");
    }

    #[test]
    fn tab_cap_and_title_cap_enforced() {
        let many: Vec<(String, String, bool)> = (0..MAX_TABS + 25)
            .map(|i| (format!("https://example.com/{i}"), "t".repeat(900), i == 0))
            .collect();
        let snap = screened_snapshot(&many, MAX_TABS + 10, 1);
        assert_eq!(snap.tabs.len(), MAX_TABS);
        assert_eq!(snap.tabs[0].title.chars().count(), MAX_SESSION_TITLE_CHARS);
        assert!(snap.tabs[0].pinned);
        assert_eq!(
            snap.active,
            MAX_TABS - 1,
            "active past the cap clamps to the last kept tab"
        );
    }

    #[test]
    fn title_truncation_is_char_boundary_safe_and_strips_controls() {
        let title = format!("{}\u{1}\u{2}tail", "é🦀".repeat(400));
        let snap = screened_snapshot(&[("https://example.com/".into(), title, false)], 0, 1);
        let kept = &snap.tabs[0].title;
        assert_eq!(kept.chars().count(), MAX_SESSION_TITLE_CHARS);
        assert!(!kept.chars().any(|c| c.is_control()));
        assert!(kept.starts_with("é🦀é🦀"));
    }

    #[test]
    fn title_invisible_format_characters_are_stripped() {
        // Bidi/zero-width spoofing characters must not
        // persist into a restored tab title.
        let snap = screened_snapshot(
            &[(
                "https://example.com/".to_string(),
                "safe\u{202E}evil\u{200B}title\u{2066}x".to_string(),
                false,
            )],
            0,
            1,
        );
        assert_eq!(snap.tabs[0].title, "safeeviltitlex");
    }

    #[test]
    fn active_remaps_over_dropped_tabs_and_clamps() {
        let tabs = [
            triple("pico://history"),
            triple("https://example.com/a"),
            triple("https://example.com/?access_token=x"),
            triple("https://example.com/b"),
        ];
        assert_eq!(
            screened_snapshot(&tabs, 3, 1).active,
            1,
            "same tab, new index"
        );
        assert_eq!(
            screened_snapshot(&tabs, 2, 1).active,
            0,
            "dropped active lands on the survivor before it"
        );
        assert_eq!(
            screened_snapshot(&tabs, 0, 1).active,
            0,
            "dropped first tab lands on the first survivor"
        );
        assert_eq!(
            screened_snapshot(&tabs, 999, 1).active,
            1,
            "out-of-range active clamps to the last tab"
        );
        let empty = screened_snapshot(&[triple("pico://history")], 0, 1);
        assert!(empty.tabs.is_empty(), "all dropped means empty snapshot");
        assert_eq!(empty.active, 0);
    }

    #[test]
    fn save_rescreens_a_hand_built_snapshot() {
        let dir = scratch("rescreen");
        let path = dir.join("session.json");
        let raw = SessionSnapshot {
            tabs: vec![
                SessionTab {
                    url: "https://example.com/?access_token=sekrit".into(),
                    title: "Secret".into(),
                    pinned: false,
                },
                SessionTab {
                    url: "https://example.com/ok".into(),
                    title: "Ok".into(),
                    pinned: false,
                },
            ],
            active: 1,
            saved_ms: 7,
        };
        save_session(&path, &raw).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            !text.contains("sekrit"),
            "the secret never reaches the file"
        );
        assert!(!text.contains("access_token"));
        let loaded = load_session(&path).expect("loads");
        assert_eq!(urls(&loaded), ["https://example.com/ok"]);
        assert_eq!(loaded.active, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_corrupt_truncated_and_oversized_files_load_none() {
        let dir = scratch("corrupt");
        let path = dir.join("session.json");
        assert_eq!(load_session(&path), None, "missing file");
        std::fs::write(&path, "{not json").unwrap();
        assert_eq!(load_session(&path), None, "corrupt JSON");
        std::fs::write(&path, "{\"v\":1,\"tabs\":[{\"url\":\"https://exa").unwrap();
        assert_eq!(load_session(&path), None, "truncated JSON");
        std::fs::write(&path, " ".repeat((MAX_SESSION_BYTES as usize) + 1)).unwrap();
        assert_eq!(load_session(&path), None, "oversized file");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hand_edited_file_is_rescreened_and_capped_on_load() {
        let dir = scratch("handedited");
        let path = dir.join("session.json");
        let mut tabs = String::from(
            "{\"url\":\"https://example.com/?access_token=sekrit\",\"title\":\"S\",\"pinned\":false},\
             {\"url\":\"https://user:pass@example.com/\",\"title\":\"U\",\"pinned\":false},\
             {\"url\":\"pico://downloads\",\"title\":\"D\",\"pinned\":false},",
        );
        for i in 0..10_000 {
            tabs.push_str(&format!(
                "{{\"url\":\"https://e.co/{i}\",\"title\":\"t\",\"pinned\":false}},"
            ));
        }
        tabs.pop();
        std::fs::write(
            &path,
            format!("{{\"v\":1,\"saved_ms\":9,\"active\":9999,\"tabs\":[{tabs}]}}"),
        )
        .unwrap();
        let loaded = load_session(&path).expect("parseable file loads screened");
        assert_eq!(loaded.tabs.len(), MAX_TABS, "ten thousand tabs cap down");
        assert!(
            loaded.tabs.iter().all(|t| !t.url.contains("sekrit")
                && !t.url.contains("user:pass")
                && !t.url.starts_with("pico://")),
            "no secret, credentialed or internal tab resurrects"
        );
        assert_eq!(loaded.active, MAX_TABS - 1, "active clamps into range");
        assert_eq!(loaded.saved_ms, 9);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn old_and_future_files_load_with_defaults() {
        let dir = scratch("defaults");
        let path = dir.join("session.json");
        // No version, no stamp, no active, tab missing fields,
        // plus an unknown future field at both levels.
        std::fs::write(
            &path,
            "{\"future\":true,\"tabs\":[{\"url\":\"https://example.com/\",\"zoom\":2}]}",
        )
        .unwrap();
        let loaded = load_session(&path).expect("defaulted file loads");
        assert_eq!(urls(&loaded), ["https://example.com/"]);
        assert_eq!(loaded.tabs[0].title, "");
        assert!(!loaded.tabs[0].pinned);
        assert_eq!(loaded.active, 0);
        assert_eq!(loaded.saved_ms, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_or_missing_main_recovers_newest_complete_temp() {
        let dir = scratch("temprecovery");
        let path = dir.join("session.json");
        // A torn newest temp, an older complete temp, and a
        // hand-placed lookalike that must never be read.
        let snap = screened_snapshot(&[triple("https://example.com/kept")], 0, 55);
        save_session(&dir.join("session.json.222.tmp"), &snap).unwrap();
        std::fs::write(dir.join("session.json.111.tmp"), "{\"tabs\":[{").unwrap();
        std::fs::write(
            dir.join("session.json.bak.tmp"),
            "{\"tabs\":[{\"url\":\"https://example.com/lookalike\"}]}",
        )
        .unwrap();
        // Missing main: the complete temp restores.
        let loaded = load_session(&path).expect("temp recovers a missing main");
        assert_eq!(urls(&loaded), ["https://example.com/kept"]);
        assert_eq!(loaded.saved_ms, 55);
        // Corrupt main: same recovery, corrupt bytes untouched.
        std::fs::write(&path, "{not json").unwrap();
        let loaded = load_session(&path).expect("temp recovers a corrupt main");
        assert_eq!(urls(&loaded), ["https://example.com/kept"]);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{not json");
        // Parseable main wins over any temp, even when empty:
        // closed tabs stay closed.
        let empty = screened_snapshot(&[], 0, 66);
        save_session(&path, &empty).unwrap();
        let loaded = load_session(&path).expect("empty main loads");
        assert!(loaded.tabs.is_empty(), "a stale temp never resurrects tabs");
        assert_eq!(loaded.saved_ms, 66);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_snapshot_round_trips_as_empty() {
        let dir = scratch("empty");
        let path = dir.join("nested/session.json");
        let snap = screened_snapshot(&[triple("pico://history")], 0, 42);
        save_session(&path, &snap).unwrap();
        let loaded = load_session(&path).expect("empty snapshot loads");
        assert!(loaded.tabs.is_empty());
        assert_eq!(loaded.active, 0);
        assert_eq!(loaded.saved_ms, 42);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
