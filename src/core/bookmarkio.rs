//! Bookmark import/export in the standard Netscape HTML
//! format every browser reads and writes. Pure functions:
//! the shell owns the file dialogs, this module owns the
//! bytes. Import is forgiving (any `<A HREF=...>` anchor),
//! capped, and screens secret-bearing URLs out through the
//! same gate history uses.

use crate::core::tabcmd::has_persisted_secret;

/// Most bookmarks one import may add.
pub const MAX_IMPORT: usize = 2000;
/// Largest import file read (bytes).
pub const MAX_IMPORT_BYTES: usize = 8 * 1024 * 1024;

fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(c),
        }
    }
    out
}

/// Decode the character references a bookmark file may carry:
/// the five named escapes plus numeric references (`&#8217;`,
/// `&#x2019;`), which generators that escape everything
/// non-ASCII emit for titles a file's charset cannot hold.
/// One left-to-right pass, so a doubly-escaped `&amp;#39;`
/// decodes once, to the literal text `&#39;`. A reference
/// needs its semicolon; an unknown name stays literal. A
/// number naming no character (zero, a surrogate, past
/// U+10FFFF) becomes U+FFFD, and the C1 range reads as the
/// Windows-1252 character at that byte, as HTML parsers do.
fn unescape_html(s: &str) -> String {
    // Windows-1252 readings of 0x80..=0x9F; the five bytes
    // with no printable reading keep their control value.
    const C1: [u32; 32] = [
        0x20AC, 0x81, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, 0x02C6, 0x2030, 0x0160,
        0x2039, 0x0152, 0x8D, 0x017D, 0x8F, 0x90, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013,
        0x2014, 0x02DC, 0x2122, 0x0161, 0x203A, 0x0153, 0x9D, 0x017E, 0x0178,
    ];
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let Some(end) = rest.find(';').filter(|&e| e <= 12) else {
            out.push('&');
            rest = &rest[1..];
            continue;
        };
        let body = &rest[1..end];
        let decoded = match body {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ => body.strip_prefix('#').and_then(|num| {
                let (digits, radix) = match num.strip_prefix(['x', 'X']) {
                    Some(hex) => (hex, 16),
                    None => (num, 10),
                };
                if digits.is_empty() || !digits.bytes().all(|b| (b as char).is_digit(radix)) {
                    return None;
                }
                let value = u32::from_str_radix(digits, radix).unwrap_or(u32::MAX);
                let value = match value {
                    0x80..=0x9F => C1[(value - 0x80) as usize],
                    _ => value,
                };
                Some(
                    char::from_u32(value)
                        .filter(|c| *c != '\0')
                        .unwrap_or('\u{FFFD}'),
                )
            }),
        };
        match decoded {
            Some(c) => {
                out.push(c);
                rest = &rest[end + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Serialize bookmarks (url, title, added_ms) as a Netscape
/// bookmark file.
pub fn export_bookmarks_html(bookmarks: &[(String, String, u64)]) -> String {
    let mut out = String::from(
        "<!DOCTYPE NETSCAPE-Bookmark-file-1>\n\
         <META HTTP-EQUIV=\"Content-Type\" CONTENT=\"text/html; charset=UTF-8\">\n\
         <TITLE>Bookmarks</TITLE>\n<H1>Bookmarks</H1>\n<DL><p>\n",
    );
    for (url, title, added_ms) in bookmarks {
        let secs = added_ms / 1000;
        out.push_str(&format!(
            "    <DT><A HREF=\"{}\" ADD_DATE=\"{}\">{}</A>\n",
            escape_html(url),
            secs,
            escape_html(if title.is_empty() { url } else { title })
        ));
    }
    out.push_str("</DL><p>\n");
    out
}

/// Parse a Netscape bookmark file into (url, title) pairs.
/// Only http/https URLs survive; secret-bearing URLs are
/// screened out; duplicates collapse; the count is capped.
pub fn import_bookmarks_html(html: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let lower = html.to_ascii_lowercase();
    let mut pos = 0usize;
    while out.len() < MAX_IMPORT {
        // An anchor tag, not a longer name sharing the prefix
        // (`<abbr`): `<a` followed by whitespace or `>`. The
        // whitespace may be a tab or newline in files whose
        // exporter wraps long attribute lists.
        let mut search = pos;
        let tag_start = loop {
            let Some(rel) = lower[search..].find("<a") else {
                break None;
            };
            let at = search + rel;
            match lower.as_bytes().get(at + 2) {
                Some(b) if b.is_ascii_whitespace() || *b == b'>' => break Some(at),
                _ => search = at + 2,
            }
        };
        let Some(tag_start) = tag_start else {
            break;
        };
        let Some(tag_end_rel) = html[tag_start..].find('>') else {
            break;
        };
        let tag = &html[tag_start..tag_start + tag_end_rel];
        let tag_lower = &lower[tag_start..tag_start + tag_end_rel];
        pos = tag_start + tag_end_rel + 1;
        let Some(href_rel) = tag_lower.find("href") else {
            continue;
        };
        let after = &tag[href_rel + 4..];
        let after = after.trim_start();
        let Some(after) = after.strip_prefix('=') else {
            continue;
        };
        let after = after.trim_start();
        let url = if let Some(rest) = after.strip_prefix('"') {
            match rest.find('"') {
                Some(end) => rest[..end].to_string(),
                None => continue,
            }
        } else if let Some(rest) = after.strip_prefix('\'') {
            match rest.find('\'') {
                Some(end) => rest[..end].to_string(),
                None => continue,
            }
        } else {
            after
                .split_whitespace()
                .next()
                .unwrap_or("")
                .trim_end_matches('>')
                .to_string()
        };
        let url = unescape_html(url.trim());
        let url_lower = url.to_ascii_lowercase();
        if !(url_lower.starts_with("http://") || url_lower.starts_with("https://")) {
            continue;
        }
        if url.len() > 8192 || url.chars().any(|c| c.is_control()) {
            continue;
        }
        if has_persisted_secret(&url) {
            continue;
        }
        // Title: text up to </A>.
        let title = match lower[pos..].find("</a>") {
            Some(end) => {
                let raw = &html[pos..pos + end];
                let stripped: String = {
                    let mut s = String::new();
                    let mut in_tag = false;
                    for c in raw.chars() {
                        match c {
                            '<' => in_tag = true,
                            '>' => in_tag = false,
                            _ if !in_tag => s.push(c),
                            _ => {}
                        }
                    }
                    s
                };
                unescape_html(stripped.trim())
                    .chars()
                    .take(512)
                    .collect::<String>()
            }
            None => String::new(),
        };
        if out.iter().any(|(u, _)| u == &url) {
            continue;
        }
        out.push((url, title));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_import_round_trip() {
        let marks = vec![
            (
                "https://example.com/".to_string(),
                "Example & Co".to_string(),
                1_700_000_000_000,
            ),
            (
                "https://rust-lang.org/".to_string(),
                "Rust".to_string(),
                1_700_000_100_000,
            ),
        ];
        let html = export_bookmarks_html(&marks);
        let back = import_bookmarks_html(&html);
        assert_eq!(back.len(), 2);
        assert_eq!(back[0].0, "https://example.com/");
        assert_eq!(back[0].1, "Example & Co");
        assert_eq!(back[1].1, "Rust");
    }

    #[test]
    fn import_decodes_numeric_references() {
        // &#x6A9; is ک, &#1578; is ت; &#8217; a curly quote,
        // &#150; the C1 reading (en dash), &amp;#39; decodes
        // once to literal text, and numbers naming no
        // character become U+FFFD. Anchors split by tab and
        // newline still count; <abbr> does not.
        let html = "<DL><p>\n\
            <DT><A HREF=\"https://fa.example/\">&#x6A9;&#1578;&#1575;&#1576;</A>\n\
            <DT><A\tHREF=\"https://q.example/\">it&#8217;s &#150; ok</A>\n\
            <DT><A\nHREF=\"https://d.example/\">&amp;#39; &#0; &#xD800; &#1114112;</A>\n\
            <DT><abbr title=\"https://no.example/\">no</abbr>\n\
            </DL>";
        let got = import_bookmarks_html(html);
        assert_eq!(got.len(), 3);
        assert_eq!(got[0].1, "کتاب");
        assert_eq!(got[1].1, "it\u{2019}s \u{2013} ok");
        assert_eq!(got[2].1, "&#39; \u{FFFD} \u{FFFD} \u{FFFD}");
    }

    #[test]
    fn import_screens_and_caps() {
        let html = r#"<DL><p>
        <DT><A HREF="javascript:alert(1)">bad</A>
        <DT><A HREF="https://example.com/?access_token=secret">secret</A>
        <DT><A HREF='https://single.example/'>single</A>
        <DT><A HREF=https://bare.example/>bare</A>
        <DT><A HREF="https://single.example/">dupe</A>
        </DL>"#;
        let got = import_bookmarks_html(html);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].0, "https://single.example/");
        assert_eq!(got[1].0, "https://bare.example/");
    }
}
