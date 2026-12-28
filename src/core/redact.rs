//! Log-safe rendering of URLs and other page-shaped strings.
//!
//! pico.log is a plain-text file the user is routinely asked to
//! share when debugging. Page URLs routinely carry secrets in
//! their query string (OAuth codes in dev login flows, API keys,
//! session tokens) and Pico's own server URLs embed the root
//! token — so nothing URL-shaped reaches the log with its query
//! or fragment intact. [`redact_url`] keeps scheme + authority +
//! path (what a human needs to recognize the address) and
//! replaces the query with `?…` and the fragment with `#…`:
//! presence stays visible, contents never do. Userinfo is
//! dropped entirely (it can carry credentials).
//!
//! This is a pure display transformation — it never feeds
//! navigation.
//!
//! The path is kept for recognition, with two exceptions:
//! Pico's own server root token (`/r/<token>/…`) is hidden,
//! and matrix-parameter values (`;jsessionid=…`) are hidden
//! like query contents — both are credentials riding in
//! the path, and the log is meant to be pasted to support.

/// Maximum characters of a redacted value kept for the log.
pub const MAX_LOG_VALUE_CHARS: usize = 300;

/// Render `url` safe for the log: no userinfo, no query
/// contents, no fragment contents. Non-URL input passes through
/// the same hiding + control-stripping + length cap (callers
/// also use this for URIs from download events and error
/// strings). Strip `user[:pass]@` from every URL embedded in a
/// larger string (a raw IPC body, an error message). The
/// authority scan stops at the first delimiter that cannot
/// appear in an authority (path/query starts, quotes,
/// whitespace, angle brackets).
fn strip_embedded_userinfo(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        // Find the first ACTIONABLE `//` in `rest`.
        let mut search_from = 0usize;
        let actionable = loop {
            let Some(rel) = rest[search_from..].find("//") else {
                break None;
            };
            let pos = search_from + rel;
            if pos >= 1 && rest.as_bytes()[pos - 1] == b':' {
                break Some(pos);
            }
            let qualifies = pos == 0
                || rest[..pos].chars().last().is_some_and(|prev| {
                    prev.is_whitespace() || matches!(prev, '"' | '\'' | '<' | '(' | '=')
                });
            if qualifies {
                break Some(pos);
            }
            search_from = pos + 2;
        };
        let Some(pos) = actionable else {
            out.push_str(rest);
            return out;
        };
        let after = &rest[pos + 2..];
        let auth_len = after
            .find(|c| ['/', '?', '#', '"', '\'', '<', '>'].contains(&c) || c.is_whitespace())
            .unwrap_or(after.len());
        let authority = &after[..auth_len];
        out.push_str(&rest[..pos + 2]);
        match authority.rfind('@') {
            Some(at) => out.push_str(&authority[at + 1..]),
            None => out.push_str(authority),
        }
        rest = &after[auth_len..];
    }
}

fn is_valid_scheme(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 32
        && s.as_bytes()[0].is_ascii_alphabetic()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
}

/// Is this segment JWT-shaped (`eyJ….….…`)? The same
/// strict shape the secret screen uses.
fn is_jwt_segment(seg: &str) -> bool {
    let mut parts = seg.split('.');
    match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some(h), Some(m), Some(sig), None) => {
            h.starts_with("eyJ")
                && h.len() >= 10
                && m.len() >= 4
                && (sig.is_empty() || sig.len() >= 8)
                && [h, m, sig].iter().all(|p| {
                    p.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                })
        }
        _ => false,
    }
}

/// Long mixed-case/digit segment: token-shaped, not a slug.
fn is_opaque_segment(seg: &str) -> bool {
    seg.len() >= 16
        && seg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~'))
        && seg.bytes().any(|b| b.is_ascii_digit())
        && seg.bytes().any(|b| b.is_ascii_uppercase())
        && seg.bytes().any(|b| b.is_ascii_lowercase())
}

const PATH_SECRET_KEYWORDS: &[&str] = &[
    "reset",
    "invite",
    "invitation",
    "token",
    "verify",
    "confirm",
    "confirmation",
    "activate",
    "recover",
    "recovery",
    "auth",
    "magic",
    "magiclink",
    "verifyemail",
    "password",
];

/// Hide credential shapes that ride in a path: Pico's
/// server root token (`/r/<token>/…` → `/r/…/…`) and
/// matrix-parameter values (`;name=value` → `;name=…`).
fn scrub_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    let mut prev_was_root_marker = false;
    let mut prev_seg = "";
    let mut prev_prev_seg = "";
    for (i, seg) in path.split('/').enumerate() {
        if i > 0 {
            out.push('/');
        }
        // Pico's token shapes: `/r/<token>/…`,
        // `/__pico/events/<token>` and
        // `/__pico/reload.js/<token>` — the segment after
        // the marker is a root token, never log material.
        let after_token_marker = prev_was_root_marker
            || (prev_prev_seg == "__pico" && matches!(prev_seg, "events" | "reload.js"));
        let seg_name = seg.split(';').next().unwrap_or(seg);
        let after_keyword = PATH_SECRET_KEYWORDS
            .iter()
            .any(|k| prev_seg.eq_ignore_ascii_case(k));
        if after_token_marker && !seg.is_empty() {
            out.push('\u{2026}');
        } else if is_jwt_segment(seg_name) || (after_keyword && is_opaque_segment(seg_name)) {
            // A bearer token riding in the path itself
            // (`/reset/<token>`, a bare JWT segment): the
            // keyword stays for recognition, the value goes.
            out.push('\u{2026}');
        } else if let Some((name, _)) = seg.split_once(';') {
            out.push_str(name);
            // Keep parameter names, hide every value.
            for param in seg[name.len() + 1..].split(';') {
                out.push(';');
                match param.split_once('=') {
                    Some((key, _)) => {
                        out.push_str(key);
                        out.push_str("=\u{2026}");
                    }
                    None => {
                        // `;jsessionid<value>` with no `=`:
                        // the value is glued to the name.
                        let lower = param.to_ascii_lowercase();
                        match ["jsessionid", "phpsessid", "sessionid", "aspsessionid"]
                            .iter()
                            .find(|n| lower.starts_with(*n) && lower.len() > n.len())
                        {
                            Some(name) => {
                                out.push_str(&param[..name.len()]);
                                out.push_str("=\u{2026}");
                            }
                            None => out.push_str(param),
                        }
                    }
                }
            }
        } else {
            out.push_str(seg);
        }
        prev_was_root_marker = seg == "r";
        prev_prev_seg = prev_seg;
        prev_seg = seg;
    }
    out
}

pub fn redact_url(url: &str) -> String {
    let (scheme, rest) = match url.split_once("://") {
        Some((s, r))
            if is_valid_scheme(s)
                && !r
                    .chars()
                    .any(|c| c.is_whitespace() || matches!(c, '"' | '\'')) =>
        {
            (s, r)
        }
        _ => {
            // Not a schemed URL (an error string, a raw IPC
            // body): still hide anything behind ? or # — callers
            // pass arbitrary page-shaped text here, and a query's
            // contents are never needed to debug it. Embedded
            // URLs lose their userinfo first: it can sit
            // BEFORE any '?' and would otherwise survive the
            // cut verbatim.
            let stripped = strip_embedded_userinfo(url);
            let url = stripped.as_str();
            let cut = url.find(['?', '#']).unwrap_or(url.len());
            let mut out = scrub_path(&url[..cut]);
            let tail = &url[cut..];
            if tail.starts_with('?') {
                out.push_str("?\u{2026}");
                if tail.contains('#') {
                    out.push_str("#\u{2026}");
                }
            } else if tail.starts_with('#') {
                out.push_str("#\u{2026}");
            }
            return cap_and_clean(&out);
        }
    };
    // Authority ends at the first path/query/fragment delimiter.
    let auth_end = rest
        .find(|c| ['/', '?', '#'].contains(&c))
        .unwrap_or(rest.len());
    let authority = &rest[..auth_end];
    // Drop userinfo: it is `user[:pass]@` and never belongs in a
    // log (the LAST '@' separates it, per RFC 3986).
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let tail = &rest[auth_end..];
    let path_end = tail.find(|c| ['?', '#'].contains(&c)).unwrap_or(tail.len());
    let path = &tail[..path_end];
    let suffix = &tail[path_end..];
    let mut out = String::with_capacity(url.len().min(MAX_LOG_VALUE_CHARS) + 4);
    out.push_str(&scheme.to_ascii_lowercase());
    out.push_str("://");
    out.push_str(host_port);
    if path.contains("://") {
        out.push_str(&scrub_path(&strip_embedded_userinfo(path)));
    } else {
        out.push_str(&scrub_path(path));
    }
    if suffix.starts_with('?') {
        out.push_str("?\u{2026}");
        if suffix.contains('#') {
            out.push_str("#\u{2026}");
        }
    } else if suffix.starts_with('#') {
        out.push_str("#\u{2026}");
    }
    cap_and_clean(&out)
}

/// Redact free text that may EMBED a URL — panic payloads,
/// OS error strings, transport errors. Every whitespace-
/// separated token that looks like a URL goes through
/// [`redact_url`]; the rest passes with control characters
/// stripped and the whole line capped. A panic message must
/// never carry a query string into the shareable log.
/// A label whose following token is a credential
/// (`token: x`, `password: x`).
fn is_secret_label(label: &str) -> bool {
    let norm: String = label
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    matches!(
        norm.as_str(),
        "token"
            | "accesstoken"
            | "refreshtoken"
            | "secret"
            | "password"
            | "passwd"
            | "apikey"
            | "authorization"
            | "cookie"
            | "session"
            | "csrf"
            | "credential"
            | "credentials"
            | "privatekey"
            | "jwt"
            | "bearer"
    )
}

/// `key=value` with a secret-shaped key: returns the key
/// as written, so the caller keeps the name and hides the
/// value. Benign pairs (`count=5`) return `None`.
fn secret_key_value(token: &str) -> Option<&str> {
    let (key, value) = token.split_once('=')?;
    if value.is_empty() {
        return None;
    }
    let key_clean = key.trim_start_matches(['"', '\'', '(', '[', '{']);
    if is_secret_label(&key_clean.to_ascii_lowercase())
        || key_clean
            .to_ascii_lowercase()
            .split(['-', '_'])
            .any(|part| {
                matches!(
                    part,
                    "token"
                        | "secret"
                        | "password"
                        | "passwd"
                        | "signature"
                        | "credential"
                        | "apikey"
                        | "csrf"
                        | "jwt"
                        | "bearer"
                        | "authorization"
                        | "sessionid"
                        | "private"
                )
            })
    {
        Some(key)
    } else {
        None
    }
}

pub fn redact_free_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len().min(MAX_LOG_VALUE_CHARS));
    let mut hide_next = false;
    // After a bare `Authorization:`/`Cookie:` label: the
    // next token is the credential, unless it is the
    // scheme word (`Bearer`), whose FOLLOWING token is.
    let mut auth_pending = false;
    for (i, token) in text.split_whitespace().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        if hide_next {
            out.push('\u{2026}');
            hide_next = false;
            continue;
        }
        if auth_pending {
            auth_pending = false;
            let scheme = token.to_ascii_lowercase();
            if scheme == "bearer" || scheme == "basic" {
                out.push_str(token);
                hide_next = true;
            } else {
                out.push('\u{2026}');
            }
            continue;
        }
        let lower = token.to_ascii_lowercase();
        // `Authorization: Bearer <token>` / `Cookie: a=b`:
        // the credential is the NEXT token (or the value
        // after `=`), with no URL shape to catch it. The
        // attached spellings (`Authorization:Bearer x`,
        // `Bearer: x`, `token: x`) hide the same way.
        let label = lower.trim_end_matches([':', ',', ';']);
        if matches!(
            label,
            "bearer" | "basic" | "authorization:bearer" | "authorization:basic"
        ) || (lower.ends_with(':')
            && is_secret_label(label)
            && !matches!(label, "authorization" | "cookie"))
        {
            out.push_str(token);
            hide_next = true;
        } else if matches!(lower.as_str(), "cookie:" | "set-cookie:" | "authorization:") {
            out.push_str(token);
            auth_pending = true;
        } else if lower.starts_with("cookie:")
            || lower.starts_with("set-cookie:")
            || lower.starts_with("authorization:")
        {
            out.push_str(&token[..token.find(':').unwrap_or(token.len()) + 1]);
            out.push('\u{2026}');
        } else if is_jwt_segment(token.trim_matches(['"', '\'', ',', ';'])) {
            out.push('\u{2026}');
        } else if secret_key_value(token).is_some() {
            let key = secret_key_value(token).unwrap_or("");
            out.push_str(key);
            out.push_str("=\u{2026}");
        } else if token.contains("://")
            || token.contains('?') && token.contains('=')
            // A bare token-bearing path in free text (an
            // error string naming the events endpoint)
            // carries no scheme or query to catch it.
            || token.contains("/__pico/")
            || token.contains("/r/")
        {
            out.push_str(&redact_url(token));
        } else {
            out.push_str(token);
        }
    }
    cap_and_clean(&out)
}

pub fn is_invisible_format(c: char) -> bool {
    matches!(c,
        '\u{00AD}' | '\u{061C}' | '\u{180E}' | '\u{2028}' | '\u{2029}'
        | '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}'
        | '\u{2060}'..='\u{2064}' | '\u{2065}' | '\u{2066}'..='\u{2069}' | '\u{206A}'..='\u{206F}'
        | '\u{FEFF}' | '\u{FFF9}'..='\u{FFFB}'
        | '\u{E0001}' | '\u{E0020}'..='\u{E007F}')
}

/// Strip control characters (ANSI escapes, CR/LF smuggling,
/// NULs) and cap the length — the log file must stay
/// one-event-per-line plain text no matter what a page or path
/// throws at it.
pub fn cap_and_clean(s: &str) -> String {
    let mut out = String::with_capacity(s.len().min(MAX_LOG_VALUE_CHARS));
    for c in s.chars().take(MAX_LOG_VALUE_CHARS) {
        if c.is_control() || is_invisible_format(c) {
            out.push(' ');
        } else {
            out.push(c);
        }
    }
    if s.chars().count() > MAX_LOG_VALUE_CHARS {
        out.push_str("\u{2026}[truncated]");
    }
    out
}

#[cfg(test)]
mod tests_v28 {
    use super::*;

    #[test]
    fn invisible_format_characters_are_stripped() {
        let dirty = "title\u{2028}forged\u{202E}evil\u{200B}x\u{FEFF}";
        let clean = cap_and_clean(dirty);
        assert!(!clean.contains('\u{2028}'));
        assert!(!clean.contains('\u{202E}'));
        assert!(!clean.contains('\u{200B}'));
        assert!(!clean.contains('\u{FEFF}'));
        assert!(is_invisible_format('\u{2029}'));
        assert!(is_invisible_format('\u{2060}'));
        // The bidi isolates and the Arabic letter
        // mark — the modern spoofing set.
        assert!(is_invisible_format('\u{2066}'));
        assert!(is_invisible_format('\u{2069}'));
        assert!(is_invisible_format('\u{061C}'));
        assert!(is_invisible_format('\u{00AD}'));
        assert!(!is_invisible_format('a'));
        assert!(
            !is_invisible_format('\u{2026}'),
            "the ellipsis marker stays"
        );
    }

    #[test]
    fn tags_range_and_u2065_are_invisible_format() {
        // U+2065 and the Unicode Tags
        // range join the set; their immediate neighbours
        // outside the ranges do not.
        assert!(is_invisible_format('\u{2065}'));
        assert!(is_invisible_format('\u{E0001}'));
        assert!(is_invisible_format('\u{E0020}'));
        assert!(is_invisible_format('\u{E0041}'));
        assert!(is_invisible_format('\u{E007F}'));
        assert!(!is_invisible_format('\u{E0000}'));
        assert!(!is_invisible_format('\u{E0002}'));
        assert!(!is_invisible_format('\u{E001F}'));
        assert!(!is_invisible_format('\u{E0080}'));
        // And they are stripped from log output like the rest.
        let clean = cap_and_clean("a\u{2065}b\u{E0041}c");
        assert_eq!(clean, "a b c");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markers_show_presence_never_contents() {
        assert_eq!(
            redact_url("http://localhost:3000/login?code=SECRET&next=/x"),
            "http://localhost:3000/login?\u{2026}"
        );
        assert_eq!(
            redact_url("https://ex.test/a?x=1#y=2"),
            "https://ex.test/a?\u{2026}#\u{2026}"
        );
        assert_eq!(redact_url("https://ex.test/plain"), "https://ex.test/plain");
    }

    #[test]
    fn path_credentials_never_survive() {
        // Pico's own root token and matrix-parameter values
        // ride in the path; both are hidden, names stay.
        let out = redact_url("http://127.0.0.1:9/r/987654321/index.html");
        assert_eq!(out, "http://127.0.0.1:9/r/\u{2026}/index.html");
        let out = redact_url("https://ex.test/app;jsessionid=SECRET/page");
        assert!(!out.contains("SECRET"), "{out}");
        assert!(out.contains("jsessionid=\u{2026}"), "{out}");
        let out = redact_free_text("Authorization: Bearer SECRETTOKEN failed");
        assert!(!out.contains("SECRETTOKEN"), "{out}");
        let out = redact_free_text("Cookie: session=SECRETVALUE");
        assert!(!out.contains("SECRETVALUE"), "{out}");
    }

    #[test]
    fn pico_events_and_reload_tokens_never_survive() {
        let out = redact_url("http://127.0.0.1:9/__pico/events/987654321");
        assert_eq!(out, "http://127.0.0.1:9/__pico/events/\u{2026}");
        let out = redact_url("http://127.0.0.1:9/__pico/reload.js/987654321");
        assert!(!out.contains("987654321"), "{out}");
        // Bare paths in free text are caught too.
        let out = redact_free_text("GET /__pico/events/987654321 failed");
        assert!(!out.contains("987654321"), "{out}");
        let out = redact_free_text("serving /r/987654321/index.html now");
        assert!(!out.contains("987654321"), "{out}");
        // Ordinary lookalikes keep their segments.
        assert_eq!(
            redact_url("https://ex.test/events/2026/schedule"),
            "https://ex.test/events/2026/schedule"
        );
    }

    #[test]
    fn free_text_credential_forms_never_survive() {
        for (text, secret) in [
            ("Authorization:Bearer SECRETTOKEN failed", "SECRETTOKEN"),
            ("Bearer: SECRETTOKEN failed", "SECRETTOKEN"),
            ("api_key=SECRETVALUE retry", "SECRETVALUE"),
            ("token: SECRETVALUE retry", "SECRETVALUE"),
            ("password=SECRETVALUE retry", "SECRETVALUE"),
            (
                "jwt eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.signaturepart seen",
                "signaturepart",
            ),
        ] {
            let out = redact_free_text(text);
            assert!(!out.contains(secret), "{text} -> {out}");
        }
        // Benign key=value and labels keep their values.
        let out = redact_free_text("count=5 name=report status: ok");
        assert!(out.contains("count=5"), "{out}");
        assert!(out.contains("status: ok"), "{out}");
    }

    #[test]
    fn path_secret_segments_never_survive() {
        let out = redact_url("https://ex.test/reset/aB3dF6hJ9kL2mN5pQ8rS");
        assert!(!out.contains("aB3dF6hJ9kL2mN5pQ8rS"), "{out}");
        let out =
            redact_url("https://ex.test/auth/eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.signaturepart");
        assert!(!out.contains("signaturepart"), "{out}");
        let out = redact_url("https://ex.test/app;jsessionidSECRETVALUE/page");
        assert!(!out.contains("SECRETVALUE"), "{out}");
        // Ordinary paths keep every segment.
        assert_eq!(
            redact_url("https://ex.test/reset/how-to-reset-your-password"),
            "https://ex.test/reset/how-to-reset-your-password"
        );
        assert_eq!(
            redact_url("https://ex.test/articles/2026-roundup"),
            "https://ex.test/articles/2026-roundup"
        );
    }

    #[test]
    fn userinfo_never_survives() {
        let out = redact_url("http://user:hunter2@127.0.0.1:8080/x?y=1");
        assert!(!out.contains("hunter2"));
        assert!(out.contains("127.0.0.1:8080"));
    }
}
