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

fn unescape_html(s: &str) -> String {
    s.replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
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
        let Some(rel) = lower[pos..].find("<a ") else {
            break;
        };
        let tag_start = pos + rel;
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
