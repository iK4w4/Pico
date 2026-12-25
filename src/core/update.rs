//! Auto-update decisions, pure and testable: release parsing,
//! version comparison, checksum rules, release-notes rendering
//! model, and the pending-update journal state machine. The
//! shell half (network, staging, swap) lives in the binary's
//! updater module and only executes what is decided here.
//!
//! Trust boundary, stated plainly: the exe and its SHA-256 both
//! come from the same GitHub release, so the checksum proves
//! the download is intact and untampered in transit — it does
//! not prove anything against a compromised release account.
//! No checksum, no install; there is no override.

use std::cmp::Ordering;

pub const RELEASES_API: &str = "https://api.github.com/repos/iK4w4/Pico/releases/latest";
pub const RELEASES_PAGE: &str = "https://github.com/iK4w4/Pico/releases";
/// Argument the freshly installed copy is spawned with. It is
/// stripped before normal argument/URL handling, so a URL or
/// flag handed over by Windows can never be mistaken for it.
pub const UPDATED_ARG: &str = "--pico-updated";
/// Failed starts tolerated before the next launch rolls back.
pub const MAX_UPDATE_ATTEMPTS: u32 = 3;
/// Release-notes cap: enough for a full changelog, small enough
/// that a hostile or broken body cannot hang the dialog.
pub const MAX_NOTES_CHARS: usize = 12_000;
/// Plausible Pico.exe size window. The floor sits far below the
/// real exe (about 2.7 MB) and far above a stub or error page;
/// the cap bounds memory on the download path.
pub const MIN_EXE_BYTES: usize = 500_000;
pub const MAX_EXE_BYTES: usize = 64 * 1024 * 1024;
/// Hosts an update request may ever name, first hop and every
/// redirect hop alike.
pub const UPDATE_HOSTS: &[&str] = &[
    "api.github.com",
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseAsset {
    pub name: String,
    pub url: String,
    pub size: u64,
    /// Lowercase hex SHA-256, from GitHub's asset digest or the
    /// release-notes checksum line, when present.
    pub sha256: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    pub version: String,
    pub notes: String,
    /// Release page on GitHub. Only a github.com URL from the
    /// API is kept; anything else falls back to the index.
    pub html_url: String,
    /// Installable Pico.exe asset, when the release carries
    /// exactly one. A release without it can still be reported
    /// (up to date, or newer with a View release link).
    pub asset: Option<ReleaseAsset>,
    pub draft: bool,
    pub prerelease: bool,
}

/// Version identity for blocked/dismissed matching: leading
/// `v` and build metadata (`+...`) do not make a different
/// version, on either side of the comparison.
pub fn normalize_version(s: &str) -> &str {
    let s = s.trim();
    let s = s.strip_prefix(['v', 'V']).unwrap_or(s);
    s.split('+').next().unwrap_or(s)
}

pub fn versions_equal(a: &str, b: &str) -> bool {
    let (a, b) = (normalize_version(a), normalize_version(b));
    !a.is_empty() && a == b
}

/// A release is a prerelease when GitHub flags it OR its tag
/// carries a prerelease component; the flag alone is not
/// trusted (a `0.46.0-beta` tag with the flag off is still a
/// prerelease).
pub fn release_is_prerelease(release: &Release) -> bool {
    release.prerelease || parse_version(&release.version).is_some_and(|(_, pre)| pre)
}

/// Whether a release may be offered over `current`: strictly
/// newer (never a downgrade or the same version), never a
/// draft, and a prerelease only to a copy that is itself a
/// prerelease.
pub fn update_offered(release: &Release, current: &str) -> bool {
    if release.draft || !is_newer(&release.version, current) {
        return false;
    }
    if release_is_prerelease(release) {
        let current_is_pre = parse_version(current).is_some_and(|(_, pre)| pre);
        if !current_is_pre {
            return false;
        }
    }
    true
}

/// Refuse a downgrade, the same version, a draft, or a
/// prerelease this copy may not take — checked again at
/// install time, not only when the release was first offered.
pub fn install_guard(release: &Release, current: &str) -> Result<(), String> {
    if update_offered(release, current) {
        Ok(())
    } else {
        Err(format!(
            "version {} is not newer than this copy ({current}); nothing was installed",
            release.version
        ))
    }
}

/// Pre-download checksum gate: a release with no SHA-256 can
/// never install, so say so before spending the bandwidth.
pub fn checksum_preflight(release: &Release) -> Result<(), String> {
    match &release.asset {
        None => Err(
            "this release has no Pico.exe to install; use View release to download it by hand"
                .into(),
        ),
        Some(asset) if asset.sha256.is_none() => Err(
            "this release has no SHA-256 checksum, so an update cannot be checked; nothing was downloaded"
                .into(),
        ),
        Some(asset)
            if asset.size < MIN_EXE_BYTES as u64 || asset.size > MAX_EXE_BYTES as u64 =>
        {
            Err(
                "this release's Pico.exe size is not plausible; nothing was downloaded".into(),
            )
        }
        Some(_) => Ok(()),
    }
}

/// SHA-256 named in the release notes, as a fallback when the
/// API gives the asset no digest: a `SHA-256: <hex>` line, or
/// a `<hex>  Pico.exe` checksum line bound to Pico.exe by
/// name (a hash line for the .7z never matches). Two different
/// values mean no value.
pub fn notes_checksum(notes: &str) -> Option<String> {
    let mut found: Option<String> = None;
    for line in notes.lines() {
        let Some(candidate) = checksum_line_value(line) else {
            continue;
        };
        match &found {
            None => found = Some(candidate),
            Some(prev) if *prev != candidate => return None,
            _ => {}
        }
    }
    found
}

/// The hex value of one checksum line, when the line is one.
fn checksum_line_value(line: &str) -> Option<String> {
    let line = line.trim().trim_matches('`');
    let candidate = if let Some(rest) = line
        .strip_prefix("SHA-256:")
        .or_else(|| line.strip_prefix("SHA256:"))
        .or_else(|| line.strip_prefix("sha256:"))
    {
        rest.trim().trim_matches('`')
    } else if let Some((hex, name)) = line.split_once(char::is_whitespace) {
        if name
            .trim()
            .trim_start_matches('*')
            .eq_ignore_ascii_case("Pico.exe")
        {
            hex
        } else {
            return None;
        }
    } else {
        return None;
    };
    if candidate.len() == 64 && candidate.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(candidate.to_ascii_lowercase())
    } else {
        None
    }
}

/// Parse "v1.2.3" / "1.2" / "1.2.3-beta" into comparable
/// parts. A prerelease suffix sorts before the plain release.
pub fn parse_version(s: &str) -> Option<(Vec<u64>, bool)> {
    let (parts, pre) = parse_version_full(s)?;
    Some((parts, pre.is_some()))
}

fn parse_version_full(s: &str) -> Option<(Vec<u64>, Option<Vec<String>>)> {
    let s = s.trim().trim_start_matches(['v', 'V']);
    let s = s.split('+').next().unwrap_or(s);
    let (core, pre) = match s.split_once('-') {
        Some((c, suffix)) => {
            if suffix.is_empty()
                || !suffix
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
            {
                return None;
            }
            (
                c,
                Some(suffix.split('.').map(str::to_string).collect::<Vec<_>>()),
            )
        }
        None => (s, None),
    };
    if pre
        .as_ref()
        .is_some_and(|ids| ids.iter().any(|id| id.is_empty()))
    {
        return None;
    }
    let mut parts = Vec::new();
    for p in core.split('.') {
        if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        parts.push(p.parse::<u64>().ok()?);
    }
    if parts.is_empty() {
        return None;
    }
    Some((parts, pre))
}

pub fn version_cmp(a: &str, b: &str) -> Option<Ordering> {
    let (mut pa, prea) = parse_version_full(a)?;
    let (mut pb, preb) = parse_version_full(b)?;
    let n = pa.len().max(pb.len());
    pa.resize(n, 0);
    pb.resize(n, 0);
    Some(match pa.cmp(&pb) {
        Ordering::Equal => match (prea, preb) {
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (Some(a_ids), Some(b_ids)) => cmp_prerelease(&a_ids, &b_ids),
            (None, None) => Ordering::Equal,
        },
        other => other,
    })
}

/// Semver prerelease order: numeric identifiers compare as
/// numbers and sort before text ones; a shorter list that is a
/// prefix of the longer sorts first.
fn cmp_prerelease(a: &[String], b: &[String]) -> Ordering {
    for (x, y) in a.iter().zip(b) {
        let ord = match (x.parse::<u64>(), y.parse::<u64>()) {
            (Ok(xn), Ok(yn)) => xn.cmp(&yn),
            (Ok(_), Err(_)) => Ordering::Less,
            (Err(_), Ok(_)) => Ordering::Greater,
            (Err(_), Err(_)) => x.cmp(y),
        };
        if ord != Ordering::Equal {
            return ord;
        }
    }
    a.len().cmp(&b.len())
}

pub fn is_newer(candidate: &str, current: &str) -> bool {
    version_cmp(candidate, current) == Some(Ordering::Greater)
}

/// Pick the installable asset: exactly one asset named
/// Pico.exe (case-insensitive). Zero means the release cannot
/// self-install; two or more is ambiguous and also refused —
/// never guess which exe is the real one.
pub fn pick_asset(assets: &[ReleaseAsset]) -> Option<ReleaseAsset> {
    let mut matches = assets
        .iter()
        .filter(|a| a.name.eq_ignore_ascii_case("Pico.exe"));
    let first = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    Some(first.clone())
}

/// Is this URL one an update request may name? https only, no
/// userinfo, no non-443 port, exact host on the allowlist
/// (case-insensitive, trailing dot refused).
pub fn update_url_allowed(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or("");
    if authority.contains('@') || authority.ends_with('.') {
        return false;
    }
    let host = match authority.rsplit_once(':') {
        Some((h, "443")) => h,
        Some(_) => return false,
        None => authority,
    };
    UPDATE_HOSTS.iter().any(|h| host.eq_ignore_ascii_case(h))
}

pub fn parse_release_json(text: &str) -> Result<Release, String> {
    let v: serde_json::Value =
        serde_json::from_str(text).map_err(|_| "release data unreadable".to_string())?;
    // Draft/prerelease are recorded, not errors: update_offered
    // decides, so a manual check can still answer "up to date".
    let draft = v.get("draft").and_then(|d| d.as_bool()) == Some(true);
    let flagged_prerelease = v.get("prerelease").and_then(|d| d.as_bool()) == Some(true);
    let tag = v
        .get("tag_name")
        .and_then(|t| t.as_str())
        .ok_or("release has no version tag")?;
    let Some((_, tag_is_prerelease)) = parse_version(tag) else {
        return Err("the latest release tag is not a version".into());
    };
    let prerelease = flagged_prerelease || tag_is_prerelease;
    let body = v.get("body").and_then(|b| b.as_str()).unwrap_or("").trim();
    // The checksum line is searched in the full notes (capped
    // at 256k chars so a hostile body stays bounded) BEFORE
    // the display notes are truncated: a checksum past the
    // display cap must still be found and cross-checked.
    let checksum_notes: String = body.chars().take(256_000).collect();
    let notes: String = body.chars().take(MAX_NOTES_CHARS).collect();
    let mut assets = Vec::new();
    if let Some(list) = v.get("assets").and_then(|a| a.as_array()) {
        for a in list.iter().take(64) {
            let (Some(name), Some(url)) = (
                a.get("name").and_then(|n| n.as_str()),
                a.get("browser_download_url").and_then(|u| u.as_str()),
            ) else {
                continue;
            };
            if !update_url_allowed(url) {
                continue;
            }
            let sha256 = a
                .get("digest")
                .and_then(|d| d.as_str())
                .and_then(|d| d.strip_prefix("sha256:"))
                .map(|d| d.to_ascii_lowercase())
                .filter(|d| d.len() == 64 && d.bytes().all(|b| b.is_ascii_hexdigit()));
            assets.push(ReleaseAsset {
                name: name.to_string(),
                url: url.to_string(),
                size: a.get("size").and_then(|s| s.as_u64()).unwrap_or(0),
                sha256,
            });
        }
    }
    let mut asset = pick_asset(&assets);
    if let Some(asset) = &mut asset {
        // Digest first; the notes checksum only fills a missing
        // digest, and a disagreement between the two aborts:
        // installing on a coin flip between checksums is worse
        // than not installing.
        match (&asset.sha256, notes_checksum(&checksum_notes)) {
            (None, Some(from_notes)) => asset.sha256 = Some(from_notes),
            (Some(digest), Some(from_notes)) if *digest != from_notes => {
                return Err(
                    "the release checksum in the notes does not match the download digest; not installed"
                        .into(),
                );
            }
            _ => {}
        }
    }
    let html_url = v
        .get("html_url")
        .and_then(|u| u.as_str())
        .filter(|u| u.starts_with("https://github.com/"))
        .unwrap_or(RELEASES_PAGE)
        .to_string();
    Ok(Release {
        version: tag.trim().trim_start_matches(['v', 'V']).to_string(),
        notes,
        html_url,
        asset,
        draft,
        prerelease,
    })
}

// --- Release notes: markdown subset -> styled blocks ---
// Notes are untrusted text. They are parsed into plain blocks
// and rendered as text only; markup never becomes HTML, links
// are never clickable, and checksum lines are dropped.

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NoteSpan {
    pub text: String,
    pub bold: bool,
    pub code: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NoteBlock {
    Heading(String),
    Section(String),
    Bullet(Vec<NoteSpan>),
    Para(Vec<NoteSpan>),
}

/// Inline markup: bold, code, link text kept,
/// *italic* and _italic_ -> plain. Unclosed markers stay
/// literal. Control and bidi-format characters are stripped.
pub fn parse_note_spans(text: &str) -> Vec<NoteSpan> {
    let clean: String = text.chars().filter(|c| !is_invisible(*c)).collect();
    let mut spans: Vec<NoteSpan> = Vec::new();
    let mut plain = String::new();
    let mut rest = clean.as_str();
    while !rest.is_empty() {
        let mut consumed = false;
        if let Some(after) = rest.strip_prefix("**") {
            if let Some(end) = after.find("**").filter(|&e| e > 0) {
                if !plain.is_empty() {
                    spans.push(NoteSpan {
                        text: std::mem::take(&mut plain),
                        bold: false,
                        code: false,
                    });
                }
                spans.push(NoteSpan {
                    text: after[..end].to_string(),
                    bold: true,
                    code: false,
                });
                rest = &after[end + 2..];
                consumed = true;
            }
        } else if let Some(after) = rest.strip_prefix('`') {
            if let Some(end) = after.find('`').filter(|&e| e > 0) {
                if !plain.is_empty() {
                    spans.push(NoteSpan {
                        text: std::mem::take(&mut plain),
                        bold: false,
                        code: false,
                    });
                }
                spans.push(NoteSpan {
                    text: after[..end].to_string(),
                    bold: false,
                    code: true,
                });
                rest = &after[end + 1..];
                consumed = true;
            }
        } else if rest.starts_with('[') {
            if let Some(close) = rest.find("](") {
                if let Some(end) = rest[close + 2..].find(')') {
                    plain.push_str(&rest[1..close]);
                    rest = &rest[close + 2 + end + 1..];
                    consumed = true;
                }
            }
        } else if rest.starts_with('*') || rest.starts_with('_') {
            let mark = rest.chars().next().unwrap_or('*');
            let after = &rest[mark.len_utf8()..];
            if !after.starts_with(mark) {
                if let Some(end) = after.find(mark).filter(|&e| e > 0) {
                    let inner = &after[..end];
                    if !inner.contains(char::is_whitespace) {
                        plain.push_str(inner);
                        rest = &after[end + mark.len_utf8()..];
                        consumed = true;
                    }
                }
            }
        }
        if !consumed {
            let ch = rest.chars().next().unwrap_or('\0');
            plain.push(ch);
            rest = &rest[ch.len_utf8()..];
        }
    }
    if !plain.is_empty() {
        spans.push(NoteSpan {
            text: plain,
            bold: false,
            code: false,
        });
    }
    spans
}

fn is_invisible(c: char) -> bool {
    c.is_control() && c != '\t'
        || matches!(c,
            '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{2064}' | '\u{feff}')
}

/// Whole notes -> blocks. Wrapped continuation lines join the
/// bullet or paragraph above them; blank lines, rules, HTML
/// comments and checksum lines are dropped.
pub fn parse_notes(notes: &str) -> Vec<NoteBlock> {
    let mut blocks: Vec<NoteBlock> = Vec::new();
    for raw in notes.lines() {
        let line = raw.trim();
        if line.is_empty()
            || line == "---"
            || line == "***"
            || line.starts_with("<!--")
            || checksum_line_value(line).is_some()
        {
            continue;
        }
        let plain_of = |t: &str| {
            parse_note_spans(t)
                .into_iter()
                .map(|s| s.text)
                .collect::<String>()
                .trim()
                .to_string()
        };
        if let Some(t) = line.strip_prefix("### ") {
            blocks.push(NoteBlock::Section(plain_of(t)));
        } else if let Some(t) = line.strip_prefix("## ").or_else(|| line.strip_prefix("# ")) {
            blocks.push(NoteBlock::Heading(plain_of(t)));
        } else if let Some(t) = line
            .strip_prefix("- ")
            .or_else(|| line.strip_prefix("* "))
            .or_else(|| line.strip_prefix("+ "))
        {
            blocks.push(NoteBlock::Bullet(parse_note_spans(t.trim())));
        } else if let Some(last) = blocks.last_mut() {
            let extra = parse_note_spans(line);
            match last {
                NoteBlock::Bullet(spans) | NoteBlock::Para(spans) => {
                    spans.push(NoteSpan {
                        text: " ".into(),
                        bold: false,
                        code: false,
                    });
                    spans.extend(extra);
                }
                _ => blocks.push(NoteBlock::Para(extra)),
            }
        } else {
            blocks.push(NoteBlock::Para(parse_note_spans(line)));
        }
    }
    blocks
}

/// Release notes as plain lines, markup stripped.
pub fn notes_plain(notes: &str) -> String {
    let mut out = String::new();
    for block in parse_notes(notes) {
        match block {
            NoteBlock::Heading(t) | NoteBlock::Section(t) => {
                out.push_str(&t);
                out.push('\n');
            }
            NoteBlock::Bullet(spans) => {
                out.push_str("\u{2022} ");
                for span in spans {
                    out.push_str(&span.text);
                }
                out.push('\n');
            }
            NoteBlock::Para(spans) => {
                for span in spans {
                    out.push_str(&span.text);
                }
                out.push('\n');
            }
        }
    }
    out.trim_end().to_string()
}

// --- Notification policy ---
// Ask once per version with a notice; after Later, that
// version only keeps the quiet F1 entry. A newer version asks
// again. Checks off means no nag, unless the user just asked
// by hand, which always answers.

pub fn update_banner_visible(
    release_version: Option<&str>,
    dismissed_version: &str,
    checks_enabled: bool,
    found_manually: bool,
) -> bool {
    let Some(version) = release_version else {
        return false;
    };
    if versions_equal(version, dismissed_version) {
        return false;
    }
    checks_enabled || found_manually
}

// --- Download verification ---

/// MZ header, PE signature at the header's own offset, x86-64
/// machine, PE32+ optional header. A hash-matching non-program
/// (an archive uploaded under the exe name) is refused.
pub fn is_pe_exe(bytes: &[u8]) -> bool {
    if bytes.len() < 64 || &bytes[..2] != b"MZ" {
        return false;
    }
    let off = u32::from_le_bytes([bytes[60], bytes[61], bytes[62], bytes[63]]) as usize;
    let Some(pe) = bytes.get(off..off + 24) else {
        return false;
    };
    if &pe[..4] != b"PE\0\0" {
        return false;
    }
    // COFF header: machine 0x8664 (x86-64).
    if pe[4..6] != [0x64, 0x86] {
        return false;
    }
    let u16_at = |i: usize| u16::from_le_bytes([pe[i], pe[i + 1]]) as usize;
    let sections = u16_at(6);
    let optional_size = u16_at(20);
    let characteristics = u16_at(22);
    // IMAGE_FILE_DLL: a DLL renamed to Pico.exe is not a
    // program, however well it hashes.
    if characteristics & 0x2000 != 0 || sections == 0 {
        return false;
    }
    // Optional header magic 0x20B (PE32+), inside the declared
    // optional-header size.
    if optional_size < 2 || bytes.get(off + 24..off + 26) != Some([0x0b, 0x02].as_slice()) {
        return false;
    }
    // Section table must lie inside the file, and every
    // section's raw data must lie inside it too: a truncated
    // image is refused even when its headers parse.
    let Some(table) = (off + 24).checked_add(optional_size) else {
        return false;
    };
    let Some(table_end) = sections.checked_mul(40).and_then(|n| table.checked_add(n)) else {
        return false;
    };
    if table_end > bytes.len() {
        return false;
    }
    for i in 0..sections {
        let header = &bytes[table + i * 40..table + (i + 1) * 40];
        let raw_size =
            u32::from_le_bytes([header[16], header[17], header[18], header[19]]) as usize;
        let raw_ptr = u32::from_le_bytes([header[20], header[21], header[22], header[23]]) as usize;
        if raw_size > 0 {
            match raw_ptr.checked_add(raw_size) {
                Some(end) if raw_ptr > 0 && end <= bytes.len() => {}
                _ => return false,
            }
        }
    }
    true
}

pub fn verify_download(bytes: &[u8], asset: &ReleaseAsset) -> Result<(), String> {
    // No checksum, no install: size and MZ magic alone never
    // prove the download is the release asset.
    let Some(want) = &asset.sha256 else {
        return Err(
            "this release has no SHA-256 checksum, so the download cannot be checked; nothing was installed"
                .into(),
        );
    };
    if asset.size == 0 || bytes.len() as u64 != asset.size {
        return Err(format!(
            "the download did not finish ({} of {} bytes); nothing was installed",
            bytes.len(),
            asset.size
        ));
    }
    if !(MIN_EXE_BYTES..=MAX_EXE_BYTES).contains(&bytes.len()) {
        return Err("the download is not a plausible Pico.exe; nothing was installed".into());
    }
    if !is_pe_exe(bytes) {
        return Err("the download is not a Windows program; nothing was installed".into());
    }
    if super::sha256::sha256_hex(bytes) != *want {
        return Err("the download does not match its SHA-256 checksum, so it was thrown away; nothing was installed".into());
    }
    Ok(())
}

// --- Pending-update journal ---
// Written to the data folder before the swap, bound to the
// exe path it belongs to (several Pico copies can share one
// data folder; a journal for another copy is ignored). Each
// launch of the new copy counts one attempt until it proves
// healthy; past MAX_UPDATE_ATTEMPTS the launch rolls back and
// the version is blocked from auto-offer, so a bad release
// cannot loop update -> crash -> rollback -> re-offer.

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Journal {
    /// Absolute path of the exe this journal belongs to.
    pub exe_path: String,
    pub from_version: String,
    pub to_version: String,
    /// Launches of the new copy that have not yet proven
    /// healthy.
    #[serde(default)]
    pub attempts: u32,
    /// The new copy reached a healthy start at least once.
    #[serde(default)]
    pub confirmed: bool,
    /// Version rolled back from; never auto-offered again.
    #[serde(default)]
    pub blocked_version: String,
    /// A swapped-in copy is awaiting its healthy-start proof.
    /// False after confirmation or rollback; the journal then
    /// only remembers the blocked version, if any.
    #[serde(default)]
    pub pending: bool,
}

impl Journal {
    pub fn new(exe_path: String, from_version: String, to_version: String) -> Self {
        Self {
            exe_path,
            from_version,
            to_version,
            attempts: 0,
            confirmed: false,
            blocked_version: String::new(),
            pending: true,
        }
    }

    /// A journal is only acted on when it names this exe and
    /// carries parseable versions. Anything else is ignored
    /// (and quarantined by the shell), never guessed at.
    pub fn applies_to(&self, exe_path: &str) -> bool {
        paths_equal(&self.exe_path, exe_path)
            && parse_version(&self.from_version).is_some()
            && parse_version(&self.to_version).is_some()
    }
}

/// Windows path equality for journal binding: case-insensitive,
/// separator-insensitive, verbatim prefix ignored.
pub fn paths_equal(a: &str, b: &str) -> bool {
    fn norm(p: &str) -> String {
        p.trim()
            .strip_prefix(r"\\?\")
            .unwrap_or(p.trim())
            .replace('/', "\\")
            .trim_end_matches('\\')
            .to_ascii_lowercase()
    }
    !a.trim().is_empty() && norm(a) == norm(b)
}

/// What a launch must do about a pending journal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LaunchAction {
    /// No pending update for this exe: run normally.
    Run,
    /// Count this launch as an attempt, persist, then run.
    CountAndRun,
    /// Healthy already proven: clear the journal, run.
    ClearAndRun,
    /// Too many unproven starts: restore the backup, block
    /// the version, relaunch the restored exe.
    Rollback,
}

pub fn launch_action(journal: Option<&Journal>, exe_path: &str) -> LaunchAction {
    let Some(journal) = journal else {
        return LaunchAction::Run;
    };
    if !journal.applies_to(exe_path) || !journal.pending {
        return LaunchAction::Run;
    }
    if journal.confirmed {
        return LaunchAction::ClearAndRun;
    }
    if journal.attempts >= MAX_UPDATE_ATTEMPTS {
        return LaunchAction::Rollback;
    }
    LaunchAction::CountAndRun
}

/// A version is auto-offered only when it is offered at all
/// and was not already rolled back from. Manual check may
/// still show it; installing again is an explicit choice.
pub fn auto_offered(release: &Release, current: &str, blocked_version: &str) -> bool {
    update_offered(release, current) && !versions_equal(&release.version, blocked_version)
}

/// Why an install must refuse because of the journal already
/// on disk. A pending journal means a swap already landed (or
/// is in flight) awaiting its healthy-start proof: installing
/// again would destroy that copy's rollback exe. A pending
/// journal for a different exe copy must never be overwritten
/// either. A journal too malformed to bind to any exe blocks
/// nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JournalInstallBlock {
    None,
    ThisExePending,
    OtherExePending,
}

pub fn journal_install_block(journal: Option<&Journal>, exe_path: &str) -> JournalInstallBlock {
    let Some(journal) = journal else {
        return JournalInstallBlock::None;
    };
    if !journal.pending {
        return JournalInstallBlock::None;
    }
    if paths_equal(&journal.exe_path, exe_path) {
        // Pending for this exe, even if its version fields are
        // damaged: refuse rather than guess.
        return JournalInstallBlock::ThisExePending;
    }
    if journal.applies_to(&journal.exe_path) {
        return JournalInstallBlock::OtherExePending;
    }
    JournalInstallBlock::None
}

/// Downloading/staging is refused while this exe has a
/// pending journal (any version): the swap already landed,
/// and staging a second install endangers the rollback copy.
pub fn pending_journal_blocks_download(journal: Option<&Journal>, exe_path: &str) -> bool {
    journal_install_block(journal, exe_path) == JournalInstallBlock::ThisExePending
}

/// The marked `.old` may be deleted on healthy-start proof
/// only when a journal existed, bound to this exe, still
/// pending confirmation. A missing, corrupt or other-copy
/// journal proves nothing, so the `.old` stays.
pub fn confirm_may_delete_old(journal: Option<&Journal>, exe_path: &str) -> bool {
    journal.is_some_and(|j| j.pending && j.applies_to(exe_path))
}

/// Auto-check throttle: at most one automatic check per
/// interval; a last-check stamp in the future (clock skew)
/// counts as due rather than suppressing checks for days.
pub fn auto_check_due(now_ms: u64, last_check_ms: u64, interval_ms: u64) -> bool {
    if last_check_ms == 0 || last_check_ms > now_ms.saturating_add(86_400_000) {
        return true;
    }
    now_ms.saturating_sub(last_check_ms) >= interval_ms
}
