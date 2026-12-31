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
/// Minimum spacing between counted attempts. Launches inside
/// this window of the last counted attempt are the same
/// start episode — a Ctrl+N window spawned beside a copy
/// that has not reached Ready yet, or a quick reopen — not
/// another failed start, so they do not count.
pub const ATTEMPT_COUNT_INTERVAL_MS: u64 = 30_000;
/// Asset-list cap for a release. The whole list is scanned
/// for the exactly-one Pico.exe rule (a duplicate past any
/// scan window must still refuse); a list longer than this
/// is not a plausible Pico release and is refused outright.
pub const MAX_RELEASE_ASSETS: usize = 512;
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
    if a.is_empty() || b.is_empty() {
        return false;
    }
    // Parsed equality, matching `version_cmp`: 1.0 and
    // 1.0.0 are the same version, so an equivalent-form
    // tag cannot slip a rolled-back version past the
    // staged-install guard. Unparseable strings keep the
    // exact-string rule.
    match version_cmp(a, b) {
        Some(std::cmp::Ordering::Equal) => true,
        Some(_) => false,
        None => a == b,
    }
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
    // At most one leading v: "vv1.2.3" is not a version tag.
    let s = s.trim();
    let s = s.strip_prefix(['v', 'V']).unwrap_or(s);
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
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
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
    // Scan the WHOLE asset list for the exactly-one rule: a
    // second Pico.exe past a scan window is still a
    // duplicate and still refuses. The list itself is capped
    // at a plausible size; past the cap the release is
    // refused rather than partially judged. A Pico.exe on a
    // disallowed host still counts toward the duplicate
    // rule — two assets carrying the name is ambiguous
    // whatever hosts they name — it just cannot be picked.
    let mut pico_named = 0usize;
    let mut candidate: Option<ReleaseAsset> = None;
    if let Some(list) = v.get("assets").and_then(|a| a.as_array()) {
        if list.len() > MAX_RELEASE_ASSETS {
            return Err("the release lists too many assets; not installed".into());
        }
        for a in list {
            let Some(name) = a.get("name").and_then(|n| n.as_str()) else {
                continue;
            };
            if !name.eq_ignore_ascii_case("Pico.exe") {
                continue;
            }
            pico_named += 1;
            let Some(url) = a.get("browser_download_url").and_then(|u| u.as_str()) else {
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
            candidate = Some(ReleaseAsset {
                name: name.to_string(),
                url: url.to_string(),
                size: a.get("size").and_then(|s| s.as_u64()).unwrap_or(0),
                sha256,
            });
        }
    }
    let mut asset = if pico_named == 1 { candidate } else { None };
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
        version: tag
            .trim()
            .strip_prefix(['v', 'V'])
            .unwrap_or(tag.trim())
            .to_string(),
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
    /// Wall-clock ms of the last counted attempt; launches
    /// inside [`ATTEMPT_COUNT_INTERVAL_MS`] of it are the
    /// same start episode and do not count again.
    #[serde(default)]
    pub last_attempt_ms: u64,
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
            last_attempt_ms: 0,
        }
    }

    /// The journal after a launch that is NOT running
    /// `to_version` settles a pending update: the swap never
    /// landed (power cut between the journal write and the
    /// rename), or the user restored/installed another copy
    /// by hand. Pending clears and attempts reset; the
    /// `.old` copy is never touched by settling. The
    /// to-version is blocked only when it demonstrably
    /// launched unconfirmed (`attempts > 0`, never confirmed)
    /// and the from-version is running again — that is a
    /// manual revert of a bad copy, and re-offering it would
    /// loop. A swap that never landed blocks nothing: the
    /// update may simply be retried.
    pub fn settled(&self, current_version: &str) -> Journal {
        let mut settled = self.clone();
        settled.pending = false;
        settled.confirmed = false;
        settled.attempts = 0;
        settled.last_attempt_ms = 0;
        if self.attempts > 0
            && !self.confirmed
            && versions_equal(current_version, &self.from_version)
        {
            settled.blocked_version = self.to_version.clone();
        }
        settled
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
    /// Pending, but this launch is not running the
    /// to-version: the swap never landed (or another copy
    /// was restored by hand). Settle the journal via
    /// [`Journal::settled`] and run; never count, confirm,
    /// roll back, or delete the `.old` copy.
    SettleAndRun,
    /// Managed copy, and the pending journal belongs to
    /// a different exe copy sharing the data folder:
    /// leave the record exactly as it is — that copy may
    /// still need its rollback — and run. The shell logs
    /// the standing precisely; nothing is settled,
    /// swapped, or deleted on another copy's behalf.
    LeaveOtherCopyAndRun,
}

/// Is a launch at `now_ms` a new start episode, rather than
/// part of the episode that counted at `last_attempt_ms`?
/// A stamp in the future beyond the interval is clock skew
/// and counts as due, so a wrong clock cannot suppress
/// counting (and rollback) indefinitely.
pub fn attempt_due(now_ms: u64, last_attempt_ms: u64) -> bool {
    last_attempt_ms == 0
        || now_ms >= last_attempt_ms.saturating_add(ATTEMPT_COUNT_INTERVAL_MS)
        || last_attempt_ms > now_ms.saturating_add(ATTEMPT_COUNT_INTERVAL_MS)
}

/// The pending journal is bound to the running version:
/// only a launch actually running `to_version` may count an
/// attempt, clear on proven health, or roll back. A launch
/// running the from-version (swap never landed) or any
/// other version settles the journal instead — counting or
/// rolling back the old copy for a swap that never happened
/// would punish the wrong exe.
pub fn launch_action(
    journal: Option<&Journal>,
    exe_path: &str,
    current_version: &str,
    now_ms: u64,
) -> LaunchAction {
    let Some(journal) = journal else {
        return LaunchAction::Run;
    };
    if !journal.applies_to(exe_path) || !journal.pending {
        return LaunchAction::Run;
    }
    if !versions_equal(current_version, &journal.to_version) {
        return LaunchAction::SettleAndRun;
    }
    if journal.confirmed {
        return LaunchAction::ClearAndRun;
    }
    if journal.attempts >= MAX_UPDATE_ATTEMPTS {
        return LaunchAction::Rollback;
    }
    if !attempt_due(now_ms, journal.last_attempt_ms) {
        // Same start episode as the last counted attempt
        // (concurrent Ctrl+N window, quick reopen): run
        // without counting another failed start.
        return LaunchAction::Run;
    }
    LaunchAction::CountAndRun
}

/// [`launch_action`] for a copy of a known install kind
/// (see `core::install`). A portable copy gets the
/// standing state machine untouched. A managed copy
/// never counts attempts, never confirms by deleting
/// the `.old` copy, and never rolls back — WinGet (or
/// a fresh download) owns its exe. A pending journal
/// left from a portable era at this same exe path is
/// settled via [`Journal::settled`] whatever version
/// is running: the record clears, the `.old` copy and
/// its marker are left exactly where they are, and a
/// version that demonstrably launched unconfirmed and
/// was reverted stays blocked from auto-offer. A
/// pending journal bound to a different copy is not
/// this copy's to settle.
pub fn launch_action_for_kind(
    journal: Option<&Journal>,
    exe_path: &str,
    current_version: &str,
    now_ms: u64,
    kind: super::install::InstallKind,
) -> LaunchAction {
    if !kind.managed() {
        return launch_action(journal, exe_path, current_version, now_ms);
    }
    let Some(journal) = journal else {
        return LaunchAction::Run;
    };
    if !journal.pending {
        return LaunchAction::Run;
    }
    if paths_equal(&journal.exe_path, exe_path) {
        // This exe's own record, even if its version
        // fields are damaged: settle it rather than
        // counting or rolling back a managed exe.
        LaunchAction::SettleAndRun
    } else {
        LaunchAction::LeaveOtherCopyAndRun
    }
}

/// A version is auto-offered only when it is offered at all
/// and was not already rolled back from. A manual check may
/// still SHOW it, but installing it is refused everywhere
/// (see [`staged_install_guard`]) — there is no manual
/// reinstall of a rolled-back version.
pub fn auto_offered(release: &Release, current: &str, blocked_version: &str) -> bool {
    update_offered(release, current) && !versions_equal(&release.version, blocked_version)
}

/// The blocked-version memory an install carries into the
/// new journal: only THIS exe's own. A journal bound to
/// another copy sharing the data folder must not block
/// (or be rewritten as) this copy's version.
pub fn carried_blocked_version(journal: Option<&Journal>, exe_path: &str) -> String {
    journal
        .filter(|j| j.applies_to(exe_path))
        .map(|j| j.blocked_version.clone())
        .unwrap_or_default()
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
/// pending confirmation, AND this launch is running the
/// journal's to-version. A missing, corrupt or other-copy
/// journal proves nothing, and neither does a healthy start
/// of the from-version after a swap that never landed, so
/// the `.old` stays.
pub fn confirm_may_delete_old(
    journal: Option<&Journal>,
    exe_path: &str,
    current_version: &str,
) -> bool {
    journal.is_some_and(|j| {
        j.pending && j.applies_to(exe_path) && versions_equal(current_version, &j.to_version)
    })
}

/// A clean exit before Ready is not a failed start: the
/// copy ran its event loop and shut down on request, so
/// counted attempts reset (the journal stays pending and
/// the `.old` copy stays; only Ready confirms). Bound to
/// the to-version like every other journal transition.
pub fn clean_exit_resets_attempts(
    journal: Option<&Journal>,
    exe_path: &str,
    current_version: &str,
) -> bool {
    journal.is_some_and(|j| {
        j.pending
            && !j.confirmed
            && j.attempts > 0
            && j.applies_to(exe_path)
            && versions_equal(current_version, &j.to_version)
    })
}

/// Re-check a staged update at install time (and before
/// download): strictly newer than the running copy, never
/// the blocked rolled-back version, and a prerelease only
/// over a prerelease. What was offered earlier may no
/// longer be installable — the copy may have been upgraded
/// by hand since staging, or the staged version rolled
/// back from — so the offer-time guard is never enough.
pub fn staged_install_guard(
    staged_version: &str,
    current_version: &str,
    blocked_version: &str,
) -> Result<(), String> {
    if versions_equal(staged_version, blocked_version) {
        return Err(format!(
            "version {staged_version} was rolled back before and will not be installed again; nothing was changed"
        ));
    }
    if !is_newer(staged_version, current_version) {
        return Err(format!(
            "version {staged_version} is not newer than this copy ({current_version}); nothing was installed"
        ));
    }
    let staged_is_pre = parse_version(staged_version).is_some_and(|(_, pre)| pre);
    let current_is_pre = parse_version(current_version).is_some_and(|(_, pre)| pre);
    if staged_is_pre && !current_is_pre {
        return Err(format!(
            "version {staged_version} is a prerelease and this copy is not; nothing was installed"
        ));
    }
    Ok(())
}

/// How the journal file read: absent, present, or present
/// but unreadable. Corrupt is its own state, never folded
/// into absent: a corrupt journal may be the pending proof
/// record of a swap that already landed, and installing
/// over it would destroy the rollback copy it protects.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JournalReadKind {
    Missing,
    Corrupt,
    Present,
}

/// Why download/install must refuse for this journal state,
/// when it must. The recovery is one relaunch: the launch
/// gate quarantines the corrupt record (never blind-rolls
/// back), after which installing may proceed with the
/// `.old` copy still preserved.
pub fn corrupt_journal_refusal(kind: JournalReadKind) -> Option<&'static str> {
    match kind {
        JournalReadKind::Corrupt => Some(
            "the update record is unreadable, so installing could destroy the previous copy kept for rollback; close and open Pico once, then retry. Nothing was changed",
        ),
        JournalReadKind::Missing | JournalReadKind::Present => None,
    }
}

/// First free quarantine name for a corrupt journal, given
/// the names already in its folder: `update.json.corrupt`,
/// then `update.json.corrupt-1`, `-2`, … An existing
/// quarantine file is never overwritten (on Windows a
/// rename onto it would simply fail and leave the corrupt
/// journal in place to be re-read forever).
pub fn next_quarantine_name(existing: &[String]) -> String {
    // Probe until a FREE name: the old capped loop
    // returned corrupt-1000 unchecked, which could
    // already exist and make quarantine fail, leaving
    // the corrupt journal in place.
    let mut n = 0u32;
    loop {
        let name = if n == 0 {
            "update.json.corrupt".to_string()
        } else {
            format!("update.json.corrupt-{n}")
        };
        if !existing.iter().any(|e| e.eq_ignore_ascii_case(&name)) {
            return name;
        }
        n = n.saturating_add(1);
    }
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

#[cfg(test)]
mod audit_tests {
    use super::*;

    #[test]
    fn version_tag_strips_at_most_one_v() {
        assert!(parse_version("v1.2.3").is_some());
        assert!(parse_version("V1.2.3").is_some());
        assert!(parse_version("vv1.2.3").is_none());
        assert!(parse_version("v").is_none());
    }

    #[test]
    fn update_url_authority_ends_at_query() {
        assert!(update_url_allowed("https://github.com?x=1"));
        assert!(update_url_allowed(
            "https://github.com/iK4w4/Pico/releases/download/v1/Pico.exe?sig=a@b"
        ));
        assert!(!update_url_allowed("https://github.com@evil.example/x"));
        assert!(!update_url_allowed("https://github.com.evil.example/x"));
    }
}

#[cfg(test)]
mod regression_tests {
    use super::*;

    #[test]
    fn versions_equal_uses_parsed_equality() {
        assert!(versions_equal("1.0", "1.0.0"));
        assert!(versions_equal("v0.45.3", "0.45.3"));
        assert!(!versions_equal("1.0", "1.0.1"));
        assert!(!versions_equal("", ""));
        assert!(versions_equal("nightly", "nightly"));
        assert!(!versions_equal("nightly", "stable"));
    }

    #[test]
    fn quarantine_name_probes_past_1000() {
        let mut existing = vec!["update.json.corrupt".to_string()];
        for n in 1..=1000 {
            existing.push(format!("update.json.corrupt-{n}"));
        }
        assert_eq!(next_quarantine_name(&existing), "update.json.corrupt-1001");
    }
}
