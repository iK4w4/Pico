//! Address-bar local answers: a small calculator and unit
//! converter that run entirely on this machine. No network, no
//! search engine round-trip, no logging of the query.
//!
//! Conventions:
//! - Angles are radians. `log10`/`log2`/`ln` are explicit; there
//!   is no bare `log`.
//! - Data units: `kb`/`mb`/`gb`/`tb` are decimal (1000-based,
//!   matching storage labelling); `kib`/`mib`/`gib`/`tib` are
//!   binary (1024-based). `b` is a byte; `bit` is a bit.
//! - Data rates are their own category: `Mbps`/`kbps`/`Gbps`
//!   are bits per second (the unit connections are sold in),
//!   `MB/s`/`KB/s` are bytes per second (the unit downloads
//!   show), so `100 Mbps in MB/s` is `12.5 MB/s`. Matching is
//!   case-insensitive, so the spelling carries the meaning:
//!   `mbps` is always megabits, `mb/s` always megabytes, and
//!   the detail row shows which reading was used.
//! - `gal` is the US gallon. `t`/`tonne` is 1000 kg; `ton` is
//!   the 2000 lb short ton.
//! - A comma inside a number is a thousands separator only when
//!   it sits directly between a digit and exactly three digits
//!   (`1,000 + 2` is 1002); otherwise it separates function
//!   arguments (`min(1,2)` is 1, `min(1,000,2)` is 2).
//! - `%` is modulo when an operand follows it (`10 % 3` is 1)
//!   and a postfix divide-by-100 otherwise (`50%` is 0.5).
//!   `15% of 200` is 30.
//! - Whole numbers convert between bases (`255 in hex` is
//!   `0xff`, `0b1010 in decimal` is `10`); a non-decimal source
//!   needs its `0x`/`0b`/`0o` prefix, so a bare `ff` stays a
//!   search.
//! - Colors convert between hex, rgb and hsl (`#ff8800 in rgb`
//!   is `rgb(255, 136, 0)`); the target word is required, so a
//!   bare color stays a search. Out-of-range channels are
//!   refused, never silently clamped.
//! - URL text percent-encodes both ways (`url encode a b&c`
//!   is `a%20b%26c`, `url decode a%20b%26c` is `a b&c`); only
//!   unreserved characters stay bare, a `+` decodes as a
//!   literal plus (never a guessed space), and malformed
//!   escapes stay a search.
//! - HTML text escapes both ways (`html escape <b>&</b>` is
//!   `&lt;b&gt;&amp;&lt;/b&gt;`, `html decode &lt;b&gt;` is
//!   `<b>`); the keyword and verb are required, escaping
//!   covers the five markup characters (the single quote as
//!   `&#39;`, which every parser reads), and decoding reads
//!   numeric references plus a short list of common names —
//!   an unknown name or a missing semicolon stays a search
//!   rather than guessing. Escaping is for HTML text and
//!   quoted attribute values, never a script or URL context.
//! - Hex text converts both ways (`hex encode hello` is
//!   `68656c6c6f`, `hex decode 68656c6c6f` is `hello`); the
//!   keyword and verb are required, and odd-length or
//!   non-text input stays a search.
//! - Base64 text converts both ways (`base64 encode hello`
//!   is `aGVsbG8=`, `base64 decode aGVsbG8=` is `hello`); the
//!   keyword and verb are required, decoding also accepts the
//!   URL-safe alphabet and missing padding, and a result that
//!   is not plain text stays a search.
//! - A UUID reads locally (`uuid <value>` answers its
//!   version and, for the time-based versions, the moment
//!   embedded in it, in UTC); the keyword is required, and
//!   a value that is not exactly a UUID stays a search.
//! - A cron schedule reads locally (`cron 0 9 * * 1-5`
//!   answers when it runs, in plain words); the keyword is
//!   required, five fields exactly (or an `@daily`-style
//!   alias), and anything out of range stays a search.
//! - SHA-256 hashes locally (`sha256 hello` answers the
//!   64-digit hex digest of the text's UTF-8 bytes, no
//!   trailing newline); the keyword is required, and the
//!   detail row names only the byte count, never the text
//!   itself, which may be a secret being checked.
//! - A JWT reads locally (`jwt decode <token>` answers the
//!   payload claims as JSON, with the algorithm and expiry in
//!   the detail row) instead of being pasted into a website;
//!   decoding is not verifying, so the row always says the
//!   signature was not checked, and the token itself is never
//!   echoed back.
//! - A contrast pair reads locally (`contrast #767676 #ffffff`
//!   is `4.54:1`, with the text-size verdicts in the detail
//!   row); the keyword is required, both colors are plain hex,
//!   and a translucent color stays a search — its ratio depends
//!   on whatever shows through it.
//! - JSON formats and minifies locally (`json format
//!   {"a":1}` answers the indented text, `json minify …`
//!   the compact text), read token by token so key order,
//!   duplicate names, string spellings and number lexemes
//!   survive exactly — a value round-trip would sort keys
//!   and round big integers. The keyword and verb are
//!   required, the top level is an object or array, and
//!   anything not strictly valid stays a search.
//! - A chmod mode reads both ways (`chmod 755` is
//!   `rwxr-xr-x`, `chmod rwxr-xr-x` is `755`, special bits
//!   included); the keyword is required, and a symbolic
//!   change like `u+x` stays a search — it is not a mode.
//! - An HTTP status reads locally (`http 404` answers
//!   `404 Not Found` with its class, `http not found` answers
//!   back); the keyword is required, an unrecognized in-range
//!   code reads as its class, and anything outside 100-599
//!   stays a search.
//! - A port reads locally (`port 443` is `443 HTTPS`, `port
//!   https` answers back); the keyword is required, the table
//!   is a short list of common services rather than the full
//!   registry, and a port outside it reads as its range only —
//!   system (0-1023), user (1024-49151) or dynamic/private
//!   (49152-65535, never assigned) — with no invented service.
//! - An aspect ratio reads locally (`aspect 1920x1080` is
//!   `16:9`, `aspect 16:9 width 1280` is `1280×720`); the
//!   keyword is required, width always comes first, and a
//!   scaled side that is not whole is rounded and says so.
//! - A semantic version reads and compares locally (`semver
//!   1.2.3-beta.1` names its parts, `semver 1.0.0-alpha 1.0.0`
//!   says which is newer by precedence, build metadata
//!   ignored); the keyword is required, leading zeroes and
//!   empty identifiers stay a search.
//! - A duration reads both ways (`duration 3661` is
//!   `1:01:01`, `duration 1:01:01`, `duration 1h30m` and
//!   `duration PT1H30M` answer in seconds with the clock and
//!   ISO 8601 forms in the detail row); the keyword is
//!   required, years/months/weeks have no fixed length and
//!   stay a search, and a clock part past 59 stays a search.
//! - A Roman numeral reads both ways (`roman 2026` is
//!   `MMXXVI`, `roman MMXXVI` is `2026`); the keyword is
//!   required, only the standard 1-3999 forms read (the six
//!   subtractive pairs, no symbol repeated past its limit),
//!   and a non-standard spelling stays a search.
//! - An IP address reads by its special-use block (`ip
//!   192.168.1.1` is private, `ip 172.32.0.1` is a public
//!   range because 172.16.0.0/12 ends at 172.31.255.255);
//!   the keyword is required, IPv6 reads the same way, and
//!   a public-range answer never claims the address is
//!   assigned or routed.
//! - A media type reads both ways (`mime .png` is
//!   `image/png`, `mime image/png` answers `.png`); the
//!   keyword is required, the table is a short list of
//!   common types, and an extension or type outside it
//!   stays a search — never a guessed `octet-stream`.
//! - Text counts locally (`count hello world` answers its
//!   words and characters, with code points, UTF-16 units
//!   and UTF-8 bytes in the detail row — the three counts
//!   disagree once emoji or accents appear, and a form limit
//!   may use any of them); the keyword is required, the text
//!   itself is never echoed back, and a longer paste carries
//!   its own cap instead of the query cap.
//! - Password entropy reads by length and set (`entropy 16`
//!   is about 104.9 bits for random printable characters,
//!   `entropy 6 words` about 77.5 bits for random words from
//!   a 7,776-word list); the keyword is required, no real
//!   password is ever asked for or read, and the answer says
//!   the math only holds when the choice was random.
//! - A MAC address reads locally (`mac 00-50-56-AB-CD-EF`
//!   answers the colon form, with unicast/multicast/broadcast
//!   and universal/local administration named from the two low
//!   bits of the first octet); the keyword is required, colon,
//!   hyphen, dotted and bare spellings read, and a mixed or
//!   short spelling stays a search. No vendor is named: the
//!   prefix alone does not prove one.
//! - A DNS record type reads locally (`dns MX` names what
//!   the record holds and the shape of its value, `dns 15`
//!   and `dns mail` answer back `MX`); the keyword is
//!   required, the table is the short list a domain owner
//!   meets, and a type outside it stays a search — this
//!   reads the type, it never looks a name up.
//! - A content-security-policy word reads locally (`csp
//!   script-src` names what it controls, `csp unsafe-inline`
//!   names what it allows and why it is dangerous); the
//!   keyword is required, the table is the directives and
//!   source keywords a site owner meets, and anything
//!   outside it stays a search. A pasted nonce or hash
//!   value is never echoed back.
//! - A cookie attribute reads locally (`cookie
//!   SameSite=Strict` names when the cookie rides,
//!   `cookie HttpOnly` what script cannot read, `cookie
//!   __Host-` the prefix rules); the keyword is required,
//!   `SameSite=None` and `Partitioned` name the `Secure`
//!   they demand, and anything outside the attribute list
//!   stays a search. No cookie value is ever asked for.
//! - Unix timestamps read as UTC dates (`unix 1700000000` is
//!   `2023-11-14 22:13:20 UTC`; `unix ms …` takes
//!   milliseconds), and a UTC date reads back the other way
//!   (`unix 2023-11-14 22:13:20` is `1700000000`); the keyword
//!   is required, so a bare number or date stays a search, and
//!   the answer is always UTC, never a guessed local zone.
//! - A CSS length reads locally (`css 24px` is `1.5rem` at
//!   the default 16px root, `css 1.5rem root 10` is `15px`,
//!   `css 12pt` is `16px`); the keyword is required, the root
//!   size is named in the row because a rem is only 16px
//!   while the root is, and context units (`em`, `%`, `vw`)
//!   stay a search — their size depends on the page.
//! - An ISBN reads locally (`isbn 0-306-40615-2` answers
//!   its ISBN-13 form, `isbn 978-0-306-40615-7` answers
//!   back); the keyword is required, hyphens and spaces
//!   are ignored, a wrong check digit names the expected
//!   one, a 979 number has no ISBN-10 form, and a valid
//!   check digit never claims the number was assigned.
//! - An X-Frame-Options value reads locally (`frame deny`,
//!   `frame sameorigin`, `frame allow-from`); the keyword is
//!   required, ALLOW-FROM is named obsolete and ignored
//!   whole by modern browsers, and a pasted origin after it
//!   is never echoed back.
//! - An IBAN reads locally (`iban GB82 WEST 1234 5698 7654
//!   32`); the keyword is required, spaces and hyphens are
//!   ignored, the country length and mod-97 check digits
//!   are verified, and the account number itself is never
//!   echoed back — only the country and length.
//! - A barcode number reads locally (`ean 4006381333931`,
//!   `upc 03600029145` answers the missing check digit);
//!   the keyword is required, spaces and hyphens are
//!   ignored, weights 3 and 1 count from the right, and a
//!   valid check digit never claims the number was
//!   assigned or licensed.
//! - Anything that is not clearly a calculation or conversion
//!   returns `None`: plain words, URLs, hostnames, a bare
//!   number or constant, dates, times, and phone-shaped
//!   strings included.

/// One local answer for an address-bar query.
#[derive(Debug, Clone, PartialEq)]
pub struct Answer {
    /// The result text (what Enter copies), e.g. `42` or `1.61 km`.
    pub text: String,
    /// A short label for the row, e.g. `2 + 2` or `1 mi in km`.
    pub detail: String,
}

/// Longest query considered; anything longer is a search.
const MAX_QUERY_CHARS: usize = 200;
/// Deepest nesting (parentheses, functions, unary/power chains).
const MAX_DEPTH: usize = 64;

/// Answer `query` locally if it is a calculation or a unit
/// conversion; `None` for anything else (the caller then offers
/// the usual search/navigation rows).
pub fn local_answer(query: &str) -> Option<Answer> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return None;
    }
    // A real token is longer than any calculation, so the JWT and JSON
    // paths carry their own, larger cap instead of raising the
    // cap for every query shape.
    if let Some(answer) = try_jwt(trimmed)
        .or_else(|| try_json(trimmed))
        .or_else(|| try_count(trimmed))
        .or_else(|| try_authorization(trimmed))
        .or_else(|| try_reporting_endpoints(trimmed))
    {
        return Some(answer);
    }
    if trimmed.chars().count() > MAX_QUERY_CHARS {
        return None;
    }
    // Base64 first: its padding is data, not the `=`
    // decoration stripped below. URL text rides with it: an
    // encoded value can end in `%3D`, and its payload is
    // free text, not an expression.
    if let Some(answer) = try_base64(trimmed)
        .or_else(|| try_base32(trimmed))
        .or_else(|| try_url_codec(trimmed))
        .or_else(|| try_hex(trimmed))
        .or_else(|| try_html(trimmed))
        .or_else(|| try_sha256(trimmed))
        .or_else(|| try_uuid(trimmed))
        .or_else(|| try_cron(trimmed))
        .or_else(|| try_cidr(trimmed))
        .or_else(|| try_chmod(trimmed))
        .or_else(|| try_contrast(trimmed))
        .or_else(|| try_http_status(trimmed))
        .or_else(|| try_port(trimmed))
        .or_else(|| try_aspect(trimmed))
        .or_else(|| try_semver(trimmed))
        .or_else(|| try_duration(trimmed))
        .or_else(|| try_roman(trimmed))
        .or_else(|| try_ip(trimmed))
        .or_else(|| try_mime(trimmed))
        .or_else(|| try_date(trimmed))
        .or_else(|| try_case(trimmed))
        .or_else(|| try_entropy(trimmed))
        .or_else(|| try_mac(trimmed))
        .or_else(|| try_slug(trimmed))
        .or_else(|| try_exit(trimmed))
        .or_else(|| try_dns(trimmed))
        .or_else(|| try_csp(trimmed))
        .or_else(|| try_cache(trimmed))
        .or_else(|| try_cookie(trimmed))
        .or_else(|| try_method(trimmed))
        .or_else(|| try_cors(trimmed))
        .or_else(|| try_glob(trimmed))
        .or_else(|| try_winerr(trimmed))
        .or_else(|| try_referrer(trimmed))
        .or_else(|| try_key(trimmed))
        .or_else(|| try_hsts(trimmed))
        .or_else(|| try_css(trimmed))
        .or_else(|| try_permissions(trimmed))
        .or_else(|| try_cross_origin(trimmed))
        .or_else(|| try_isbn(trimmed))
        .or_else(|| try_frame(trimmed))
        .or_else(|| try_iban(trimmed))
        .or_else(|| try_sri(trimmed))
        .or_else(|| try_coords(trimmed))
        .or_else(|| try_etag(trimmed))
        .or_else(|| try_barcode(trimmed))
        .or_else(|| try_nosniff(trimmed))
        .or_else(|| try_luhn(trimmed))
        .or_else(|| try_fetch_meta(trimmed))
        .or_else(|| try_issn(trimmed))
        .or_else(|| try_vin(trimmed))
        .or_else(|| try_clear_site_data(trimmed))
        .or_else(|| try_vary(trimmed))
        .or_else(|| try_orcid(trimmed))
        .or_else(|| try_xss_protection(trimmed))
        .or_else(|| try_doi(trimmed))
        .or_else(|| try_content_encoding(trimmed))
        .or_else(|| try_ulid(trimmed))
        .or_else(|| try_content_disposition(trimmed))
        .or_else(|| try_snowflake(trimmed))
        .or_else(|| try_www_authenticate(trimmed))
        .or_else(|| try_ksuid(trimmed))
        .or_else(|| try_alt_svc(trimmed))
        .or_else(|| try_objectid(trimmed))
        .or_else(|| try_xid(trimmed))
        .or_else(|| try_nanoid(trimmed))
        .or_else(|| try_integrity_policy(trimmed))
        .or_else(|| try_typeid(trimmed))
        .or_else(|| try_timing_allow_origin(trimmed))
        .or_else(|| try_cuid(trimmed))
        .or_else(|| try_origin_agent_cluster(trimmed))
        .or_else(|| try_push_id(trimmed))
        .or_else(|| try_dns_prefetch_control(trimmed))
        .or_else(|| try_cuid2(trimmed))
        .or_else(|| try_cross_domain_policies(trimmed))
        .or_else(|| try_base58(trimmed))
        .or_else(|| try_accept_ch(trimmed))
    {
        return Some(answer);
    }
    // One leading or trailing `=` is decoration (`=2+2`, `2+2=`).
    let stripped = trimmed.strip_prefix('=').unwrap_or(trimmed).trim();
    let stripped = stripped.strip_suffix('=').unwrap_or(stripped).trim();
    if stripped.is_empty() || is_date_or_phone(stripped) {
        return None;
    }
    try_percent_of(stripped)
        .or_else(|| try_unix_timestamp(stripped))
        .or_else(|| try_color_conversion(stripped))
        .or_else(|| try_base_conversion(stripped))
        .or_else(|| try_conversion(stripped))
        .or_else(|| try_calculation(stripped))
}

/// The query with whitespace runs collapsed, for the detail row.
fn normalized(query: &str) -> String {
    query.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Date-shaped (`2026-12-21`, `12/25/2026`, `25-12-2026`) and
/// phone-shaped (`555-123-4567`, `+1-555-123-4567`) strings are
/// not calculations, even though the dashes and slashes parse.
fn is_date_or_phone(query: &str) -> bool {
    fn digit_groups(s: &str, sep: char) -> Option<Vec<usize>> {
        let mut lens = Vec::new();
        for part in s.split(sep) {
            if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            lens.push(part.len());
        }
        Some(lens)
    }
    if let Some(lens) = digit_groups(query, '-') {
        match lens.as_slice() {
            // ISO date, day-first date with a four-digit year,
            // and the 3-3-4 phone shape.
            [4, 1..=2, 1..=2] | [1..=2, 1..=2, 4] | [3, 3, 4] => return true,
            _ => {}
        }
    }
    if let Some(rest) = query.strip_prefix('+') {
        if let Some(lens) = digit_groups(rest, '-') {
            if matches!(lens.as_slice(), [1..=3, 3, 3, 4]) {
                return true;
            }
        }
    }
    if let Some(lens) = digit_groups(query, '/') {
        if matches!(lens.as_slice(), [1..=2, 1..=2, 2] | [1..=2, 1..=2, 4]) {
            return true;
        }
    }
    false
}

// ----------------------------------------------------------------
// Number formatting
// ----------------------------------------------------------------

/// Format a finite result: integers without decimals, otherwise
/// up to ten significant digits with trailing zeros trimmed, and
/// scientific notation for very large or very small magnitudes.
/// Rounding to ten significant digits keeps `0.1 + 0.2` at `0.3`.
fn format_number(value: f64) -> String {
    if value == 0.0 {
        return "0".to_string();
    }
    let abs = value.abs();
    if value.fract() == 0.0 && abs < 1e15 {
        return format!("{}", value as i64);
    }
    // A short exact fraction at large magnitude
    // (1234567890.5) must survive: the ten-significant-
    // digit rounding below has no room for it and
    // printed 1234567891. When a few decimals round-trip
    // to the exact value, that spelling is the answer;
    // a fraction that needs binary-noise digits to
    // spell (the 0.1 + 0.2 class) does not round-trip
    // short and falls through to the rounding.
    if (1e9..1e15).contains(&abs) && value.fract() != 0.0 {
        for decimals in 1..=6usize {
            let raw = format!("{value:.decimals$}");
            if raw.parse::<f64>() == Ok(value) {
                return raw.trim_end_matches('0').trim_end_matches('.').to_string();
            }
        }
    }
    if abs >= 1e12 || abs < 1e-4 {
        // Rust renders `1.234567890e20`; trim the mantissa zeros.
        let raw = format!("{value:.9e}");
        if let Some((mantissa, exponent)) = raw.split_once('e') {
            let mantissa = mantissa.trim_end_matches('0').trim_end_matches('.');
            return format!("{mantissa}e{exponent}");
        }
        return raw;
    }
    let exponent = abs.log10().floor() as i32;
    let decimals = (9 - exponent).clamp(0, 15) as usize;
    let raw = format!("{value:.decimals$}");
    let trimmed = raw.trim_end_matches('0').trim_end_matches('.');
    if trimmed == "-0" || trimmed.is_empty() {
        "0".to_string()
    } else {
        trimmed.to_string()
    }
}

// ----------------------------------------------------------------
// Calculator: a recursive-descent parser, never an evaluator
// over arbitrary text. Grammar, loosest first:
//   expr    := term { ('+' | '-') term }
//   term    := unary { ('*' | '/' | '%'mod) unary | implicit unary }
//   unary   := ('+' | '-') unary | power
//   power   := postfix [ '^' unary ]        (right-associative)
//   postfix := primary { '%' }              (divide by 100)
//   primary := number | constant | function '(' args ')' |
//              '(' expr ')'
// Implicit multiplication applies before '(' , a function, or a
// constant (`2(3+4)`, `2pi`, `3 sqrt(4)`), never before a bare
// number, so `2 3` and phone numbers stay unanswered.
// ----------------------------------------------------------------

/// Scan an unsigned number at `pos`: digits with optional
/// thousands commas (see the module note), an optional fraction
/// (`5.`, `.5`), and an optional exponent (`1e3`, `1.5e-2`).
/// Returns the value and the position just past the number.
fn scan_number(chars: &[char], start: usize) -> Option<(f64, usize)> {
    let mut pos = start;
    let mut text = String::new();
    let mut saw_digit = false;
    loop {
        while pos < chars.len() && chars[pos].is_ascii_digit() {
            text.push(chars[pos]);
            saw_digit = true;
            pos += 1;
        }
        // Thousands separator: a comma directly before exactly
        // three digits and not a fourth. Any other comma ends
        // the number (it separates function arguments). The
        // loop repeats so `1,000,000` scans as one number.
        if saw_digit
            && pos < chars.len()
            && chars[pos] == ','
            && pos + 3 < chars.len()
            && chars[pos + 1].is_ascii_digit()
            && chars[pos + 2].is_ascii_digit()
            && chars[pos + 3].is_ascii_digit()
            && (pos + 4 >= chars.len() || !chars[pos + 4].is_ascii_digit())
        {
            text.push(chars[pos + 1]);
            text.push(chars[pos + 2]);
            text.push(chars[pos + 3]);
            pos += 4;
        } else {
            break;
        }
    }
    if pos < chars.len() && chars[pos] == '.' {
        // A fraction needs a digit on at least one side.
        let digit_after = pos + 1 < chars.len() && chars[pos + 1].is_ascii_digit();
        if saw_digit || digit_after {
            text.push('.');
            pos += 1;
            while pos < chars.len() && chars[pos].is_ascii_digit() {
                text.push(chars[pos]);
                saw_digit = true;
                pos += 1;
            }
        }
    }
    if !saw_digit {
        return None;
    }
    // Exponent, only when digits actually follow the `e`, so
    // `2e` still reads as 2 times the constant e.
    if pos < chars.len() && (chars[pos] == 'e' || chars[pos] == 'E') {
        let mut look = pos + 1;
        if look < chars.len() && (chars[look] == '+' || chars[look] == '-') {
            look += 1;
        }
        if look < chars.len() && chars[look].is_ascii_digit() {
            text.push('e');
            pos += 1;
            if pos < chars.len() && (chars[pos] == '+' || chars[pos] == '-') {
                text.push(chars[pos]);
                pos += 1;
            }
            while pos < chars.len() && chars[pos].is_ascii_digit() {
                text.push(chars[pos]);
                pos += 1;
            }
        }
    }
    let value: f64 = text.parse().ok()?;
    if value.is_finite() {
        Some((value, pos))
    } else {
        None
    }
}

struct Parser {
    chars: Vec<char>,
    pos: usize,
    depth: usize,
    /// Binary, postfix, and implicit operators seen.
    operators: usize,
    /// Function calls seen.
    functions: usize,
}

impl Parser {
    fn new(query: &str) -> Self {
        Parser {
            chars: query.chars().collect(),
            pos: 0,
            depth: 0,
            operators: 0,
            functions: 0,
        }
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(c) if c.is_whitespace()) {
            self.pos += 1;
        }
    }

    /// Parse the whole input as one expression.
    fn parse_all(&mut self) -> Option<f64> {
        let value = self.parse_expr()?;
        self.skip_ws();
        if self.pos == self.chars.len() && value.is_finite() {
            Some(value)
        } else {
            None
        }
    }

    fn parse_expr(&mut self) -> Option<f64> {
        let mut value = self.parse_term()?;
        loop {
            self.skip_ws();
            match self.peek() {
                Some(op @ ('+' | '-' | '−')) => {
                    self.pos += 1;
                    self.operators += 1;
                    let rhs = self.parse_term()?;
                    value = if op == '+' { value + rhs } else { value - rhs };
                }
                _ => return Some(value),
            }
        }
    }

    fn parse_term(&mut self) -> Option<f64> {
        let mut value = self.parse_unary()?;
        loop {
            self.skip_ws();
            match self.peek() {
                Some(op @ ('*' | '×' | '/' | '÷')) => {
                    self.pos += 1;
                    self.operators += 1;
                    let rhs = self.parse_unary()?;
                    if op == '*' || op == '×' {
                        value *= rhs;
                    } else {
                        if rhs == 0.0 {
                            return None;
                        }
                        value /= rhs;
                    }
                }
                // `%` reaches here only when an operand follows
                // it (see parse_postfix), so it is modulo.
                Some('%') => {
                    self.pos += 1;
                    self.operators += 1;
                    let rhs = self.parse_unary()?;
                    if rhs == 0.0 {
                        return None;
                    }
                    value %= rhs;
                }
                // Implicit multiplication: `2(3+4)`, `2pi`,
                // `(1+1)(2+2)`, `3 sqrt(4)`.
                Some('(' | 'π') => {
                    self.operators += 1;
                    value *= self.parse_unary()?;
                }
                Some(c) if c.is_alphabetic() && self.at_known_name() => {
                    self.operators += 1;
                    value *= self.parse_unary()?;
                }
                _ => return Some(value),
            }
        }
    }

    fn parse_unary(&mut self) -> Option<f64> {
        self.skip_ws();
        match self.peek() {
            Some(op @ ('+' | '-' | '−')) => {
                self.pos += 1;
                self.depth += 1;
                if self.depth > MAX_DEPTH {
                    return None;
                }
                let value = self.parse_unary()?;
                self.depth -= 1;
                // A leading sign alone does not make a bare
                // number a calculation, so it is not counted
                // as an operator.
                Some(if op == '+' { value } else { -value })
            }
            _ => self.parse_power(),
        }
    }

    fn parse_power(&mut self) -> Option<f64> {
        let base = self.parse_postfix()?;
        self.skip_ws();
        if self.peek() == Some('^') {
            self.pos += 1;
            self.operators += 1;
            self.depth += 1;
            if self.depth > MAX_DEPTH {
                return None;
            }
            // The exponent is a unary, which keeps `^`
            // right-associative and allows `2^-2`. Unary minus
            // sits above power, so `-2^2` is `-(2^2)`.
            let exponent = self.parse_unary()?;
            self.depth -= 1;
            Some(base.powf(exponent))
        } else {
            Some(base)
        }
    }

    fn parse_postfix(&mut self) -> Option<f64> {
        let mut value = self.parse_primary()?;
        loop {
            self.skip_ws();
            if self.peek() != Some('%') {
                return Some(value);
            }
            // `%` before an operand is modulo (handled by the
            // term loop); `%` before anything else divides the
            // value by 100 (`50%`, `50% + 10`, `(50)%`).
            let mut look = self.pos + 1;
            while look < self.chars.len() && self.chars[look].is_whitespace() {
                look += 1;
            }
            let operand_follows = match self.chars.get(look) {
                Some(c) if c.is_ascii_digit() || *c == '(' || *c == 'π' => true,
                Some(c) if *c == '.' => {
                    matches!(self.chars.get(look + 1), Some(d) if d.is_ascii_digit())
                }
                Some(c) if c.is_alphabetic() => {
                    let saved = self.pos;
                    self.pos = look;
                    let known = self.at_known_name();
                    self.pos = saved;
                    known
                }
                _ => false,
            };
            if operand_follows {
                return Some(value);
            }
            self.pos += 1;
            self.operators += 1;
            value /= 100.0;
        }
    }

    /// The identifier starting at the cursor, lowercased, with
    /// the position just past it. Identifiers are letters then
    /// letters/digits (`log10`).
    fn scan_name(&self) -> Option<(String, usize)> {
        let mut pos = self.pos;
        let mut name = String::new();
        while pos < self.chars.len() && self.chars[pos].is_alphabetic() {
            name.extend(self.chars[pos].to_lowercase());
            pos += 1;
        }
        if name.is_empty() {
            return None;
        }
        while pos < self.chars.len() && self.chars[pos].is_ascii_digit() {
            name.push(self.chars[pos]);
            pos += 1;
        }
        Some((name, pos))
    }

    /// Whether the cursor sits on a known constant or function.
    fn at_known_name(&self) -> bool {
        match self.scan_name() {
            Some((name, _)) => is_constant(&name) || is_function(&name),
            None => false,
        }
    }

    fn parse_primary(&mut self) -> Option<f64> {
        self.skip_ws();
        match self.peek()? {
            '(' => {
                self.pos += 1;
                self.depth += 1;
                if self.depth > MAX_DEPTH {
                    return None;
                }
                let value = self.parse_expr()?;
                self.depth -= 1;
                self.skip_ws();
                if self.peek() != Some(')') {
                    return None;
                }
                self.pos += 1;
                Some(value)
            }
            'π' => {
                self.pos += 1;
                Some(std::f64::consts::PI)
            }
            c if c.is_ascii_digit() || c == '.' => {
                let (value, next) = scan_number(&self.chars, self.pos)?;
                self.pos = next;
                Some(value)
            }
            c if c.is_alphabetic() => {
                let (name, next) = self.scan_name()?;
                if let Some(value) = constant_value(&name) {
                    self.pos = next;
                    return Some(value);
                }
                if !is_function(&name) {
                    return None;
                }
                self.pos = next;
                self.skip_ws();
                if self.peek() != Some('(') {
                    return None;
                }
                self.pos += 1;
                self.functions += 1;
                self.depth += 1;
                if self.depth > MAX_DEPTH {
                    return None;
                }
                let mut args = vec![self.parse_expr()?];
                loop {
                    self.skip_ws();
                    if self.peek() == Some(',') {
                        self.pos += 1;
                        args.push(self.parse_expr()?);
                    } else {
                        break;
                    }
                }
                self.depth -= 1;
                self.skip_ws();
                if self.peek() != Some(')') {
                    return None;
                }
                self.pos += 1;
                apply_function(&name, &args)
            }
            _ => None,
        }
    }
}

fn is_constant(name: &str) -> bool {
    matches!(name, "pi" | "e" | "tau")
}

fn constant_value(name: &str) -> Option<f64> {
    match name {
        "pi" => Some(std::f64::consts::PI),
        "e" => Some(std::f64::consts::E),
        "tau" => Some(std::f64::consts::TAU),
        _ => None,
    }
}

fn is_function(name: &str) -> bool {
    matches!(
        name,
        "sqrt"
            | "abs"
            | "round"
            | "floor"
            | "ceil"
            | "min"
            | "max"
            | "sin"
            | "cos"
            | "tan"
            | "asin"
            | "acos"
            | "atan"
            | "ln"
            | "log10"
            | "log2"
            | "exp"
    )
}

fn apply_function(name: &str, args: &[f64]) -> Option<f64> {
    let value = match (name, args) {
        ("sqrt", [x]) => x.sqrt(),
        ("abs", [x]) => x.abs(),
        ("floor", [x]) => x.floor(),
        ("ceil", [x]) => x.ceil(),
        ("round", [x]) => x.round(),
        // `round(x, places)` rounds to that many decimals.
        ("round", [x, places]) if places.fract() == 0.0 && places.abs() <= 15.0 => {
            let scale = 10f64.powf(*places);
            (x * scale).round() / scale
        }
        ("sin", [x]) => x.sin(),
        ("cos", [x]) => x.cos(),
        ("tan", [x]) => x.tan(),
        ("asin", [x]) => x.asin(),
        ("acos", [x]) => x.acos(),
        ("atan", [x]) => x.atan(),
        ("ln", [x]) => x.ln(),
        ("log10", [x]) => x.log10(),
        ("log2", [x]) => x.log2(),
        ("exp", [x]) => x.exp(),
        ("min", [first, rest @ ..]) => rest.iter().fold(*first, |a, b| a.min(*b)),
        ("max", [first, rest @ ..]) => rest.iter().fold(*first, |a, b| a.max(*b)),
        _ => return None,
    };
    if value.is_finite() {
        Some(value)
    } else {
        None
    }
}

/// A bare expression answers only when it contains at least one
/// operator or function call, so `42`, `-42`, `(42)`, and `pi`
/// stay searches.
fn try_calculation(query: &str) -> Option<Answer> {
    let mut parser = Parser::new(query);
    let value = parser.parse_all()?;
    if parser.operators == 0 && parser.functions == 0 {
        return None;
    }
    Some(Answer {
        text: format_number(value),
        detail: normalized(query),
    })
}

/// `15% of 200` and `15 percent of 200`. Both sides are full
/// expressions, so `(10+5)% of 200` works too.
fn try_percent_of(query: &str) -> Option<Answer> {
    // Parse from the lowercased copy throughout: lowercasing can
    // change byte lengths, so its indices must not slice `query`.
    // Expressions are case-insensitive anyway.
    let lower = query.to_lowercase();
    let split = lower.find(" of ")?;
    let left = lower[..split].trim();
    let right = lower[split + 4..].trim();
    let percent_text = left
        .strip_suffix('%')
        .or_else(|| left.strip_suffix("percent"))?
        .trim();
    if percent_text.is_empty() || right.is_empty() {
        return None;
    }
    let percent = Parser::new(percent_text).parse_all()?;
    let whole = Parser::new(right).parse_all()?;
    let value = percent / 100.0 * whole;
    if !value.is_finite() {
        return None;
    }
    Some(Answer {
        text: format_number(value),
        detail: normalized(query),
    })
}

/// `<whole number> in|to <base>`: `255 in hex` is `0xff`,
/// `0xff in decimal` is `255`, `10 to binary` is `0b1010`.
/// The source is one integer literal — decimal, or prefixed
/// `0x`/`0b`/`0o` — never an expression or a fraction, and the
/// target word is required, so bare numbers and bare `0xff`
/// stay searches. Underscores may group digits (`0xff_ff`);
/// commas may group a decimal (`1,000 in hex`). The sign rides
/// outside the prefix (`-0xff`), never two's complement.
fn try_base_conversion(query: &str) -> Option<Answer> {
    fn base_of(word: &str) -> Option<(u32, &'static str)> {
        match word {
            "binary" | "bin" => Some((2, "binary")),
            "octal" | "oct" => Some((8, "octal")),
            "decimal" | "dec" => Some((10, "decimal")),
            "hex" | "hexadecimal" => Some((16, "hex")),
            _ => None,
        }
    }
    fn render(value: i128, base: u32) -> String {
        let magnitude = value.unsigned_abs();
        let digits = match base {
            2 => format!("{magnitude:b}"),
            8 => format!("{magnitude:o}"),
            16 => format!("{magnitude:x}"),
            _ => format!("{magnitude}"),
        };
        let prefix = match base {
            2 => "0b",
            8 => "0o",
            16 => "0x",
            _ => "",
        };
        if value < 0 {
            format!("-{prefix}{digits}")
        } else {
            format!("{prefix}{digits}")
        }
    }

    let lower = query.to_lowercase();
    let mut parts = lower.split_whitespace();
    let literal = parts.next()?;
    let separator = parts.next()?;
    if separator != "in" && separator != "to" {
        return None;
    }
    let (target, target_name) = base_of(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }

    let (negative, unsigned) = match literal.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, literal.strip_prefix('+').unwrap_or(literal)),
    };
    let (source, digits) = if let Some(rest) = unsigned.strip_prefix("0x") {
        (16, rest)
    } else if let Some(rest) = unsigned.strip_prefix("0b") {
        (2, rest)
    } else if let Some(rest) = unsigned.strip_prefix("0o") {
        (8, rest)
    } else {
        (10, unsigned)
    };
    // Grouping marks only between digits: a leading, trailing or
    // doubled mark is malformed, not a number.
    let cleaned: String = digits.chars().filter(|c| *c != '_' && *c != ',').collect();
    if cleaned.is_empty()
        || digits.starts_with(['_', ','])
        || digits.ends_with(['_', ','])
        || digits.contains("__")
        || digits.contains(",,")
        || digits.contains("_,")
        || digits.contains(",_")
        || (source != 10 && digits.contains(','))
    {
        return None;
    }
    if digits.contains(',') {
        // Decimal commas are thousands separators, as in the
        // calculator: a 1-3 digit head, then groups of three.
        let mut groups = digits.split(',');
        let head_ok = groups
            .next()
            .is_some_and(|head| (1..=3).contains(&head.len()));
        if !head_ok || groups.any(|group| group.len() != 3) {
            return None;
        }
    }
    let magnitude = i128::from_str_radix(&cleaned, source).ok()?;
    let value = if negative { -magnitude } else { magnitude };
    Some(Answer {
        text: render(value, target),
        detail: format!("{} in {target_name}", render(value, source)),
    })
}

/// `sha256 <text>` (also `sha-256 <text>`): the SHA-256
/// digest of the text's UTF-8 bytes as 64 lowercase hex
/// digits, answered locally instead of pasting the value
/// into a website. The keyword is required, so a bare
/// digest or a search mentioning the algorithm stays a
/// search. The payload is everything after the keyword
/// with only the outer whitespace trimmed — inner spaces
/// are part of the message, and no newline is added, so
/// `sha256 abc` is the standard test digest. The detail
/// row carries the byte count only: the text may be a
/// secret being checked, and the row must not echo it
/// back onto the screen.
fn try_sha256(query: &str) -> Option<Answer> {
    let end = query.find(char::is_whitespace)?;
    let (keyword, rest) = (&query[..end], &query[end..]);
    if !keyword.eq_ignore_ascii_case("sha256") && !keyword.eq_ignore_ascii_case("sha-256") {
        return None;
    }
    let payload = rest.trim();
    if payload.is_empty() || payload.chars().any(char::is_control) {
        return None;
    }
    let bytes = payload.len();
    Some(Answer {
        text: super::sha256::sha256_hex(payload.as_bytes()),
        detail: format!(
            "SHA-256 \u{b7} {bytes} {}",
            if bytes == 1 { "byte" } else { "bytes" }
        ),
    })
}

/// `cidr <ipv4>/<prefix>`: read an IPv4 CIDR block locally —
/// first and last address, mask, address and usable-host
/// counts — instead of pasting it into a subnet calculator.
/// The keyword is required, so a bare address stays
/// navigation. Octets with leading zeros are refused (they
/// read as octal in some tools), as are a prefix over 32 and
/// any trailing token. A /31 keeps both addresses usable
/// (point-to-point) and a /32 is a single host; every other
/// block reserves its first and last address.
fn try_cidr(query: &str) -> Option<Answer> {
    let (keyword, rest) = query.split_once(char::is_whitespace)?;
    if !keyword.eq_ignore_ascii_case("cidr") {
        return None;
    }
    let (addr, prefix) = rest.trim().split_once('/')?;
    if prefix.is_empty()
        || prefix.len() > 2
        || !prefix.bytes().all(|b| b.is_ascii_digit())
        || (prefix.len() > 1 && prefix.starts_with('0'))
    {
        return None;
    }
    let prefix: u32 = prefix.parse().ok()?;
    if prefix > 32 {
        return None;
    }
    let mut ip: u32 = 0;
    let mut octets = 0;
    for part in addr.split('.') {
        if part.is_empty()
            || part.len() > 3
            || !part.bytes().all(|b| b.is_ascii_digit())
            || (part.len() > 1 && part.starts_with('0'))
        {
            return None;
        }
        let octet: u32 = part.parse().ok()?;
        if octet > 255 {
            return None;
        }
        ip = (ip << 8) | octet;
        octets += 1;
    }
    if octets != 4 {
        return None;
    }
    let mask: u32 = if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - prefix)
    };
    let first = ip & mask;
    let last = first | !mask;
    let total: u64 = 1u64 << (32 - prefix);
    let dotted = |v: u32| {
        format!(
            "{}.{}.{}.{}",
            v >> 24,
            (v >> 16) & 0xff,
            (v >> 8) & 0xff,
            v & 0xff
        )
    };
    let grouped = |mut n: u64| {
        let mut out = String::new();
        loop {
            let chunk = n % 1000;
            n /= 1000;
            if n == 0 {
                out = format!("{chunk}{out}");
                break;
            }
            out = format!(",{chunk:03}{out}");
        }
        out
    };
    let hosts = match prefix {
        32 => "1 usable host (single host)".to_string(),
        31 => "2 usable hosts (point-to-point)".to_string(),
        _ => format!("{} usable hosts", grouped(total - 2)),
    };
    Some(Answer {
        text: format!("{} \u{2013} {}", dotted(first), dotted(last)),
        detail: format!(
            "CIDR /{prefix} \u{b7} mask {} \u{b7} {} addresses \u{b7} {hosts}",
            dotted(mask),
            grouped(total)
        ),
    })
}

/// `chmod <mode>`: read a Unix permission mode locally,
/// both ways — octal to symbolic (`chmod 755` answers
/// `rwxr-xr-x`) and symbolic to octal (`chmod rwxr-xr-x`
/// answers `755`) — instead of opening a calculator page.
/// A leading special digit (setuid 4, setgid 2, sticky 1)
/// and its `s`/`S`/`t`/`T` spellings are read and named in
/// the detail row; a ten-character `ls -l` form (`-rwxr-xr-x`,
/// `drwxr-xr-x`) is accepted with its type letter dropped.
/// The keyword is required, and anything that is not exactly
/// one mode — a symbolic change like `u+x`, a digit past 7,
/// a trailing token — stays a search.
/// `contrast #767676 #ffffff` -> `4.54:1`: the WCAG contrast
/// ratio of two hex colors, with which text sizes it passes.
/// Order does not matter; the lighter color is the numerator.
fn try_contrast(query: &str) -> Option<Answer> {
    fn hex_color(token: &str) -> Option<[u8; 3]> {
        let digits = token.strip_prefix('#')?;
        if !matches!(digits.len(), 3 | 6) || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let mut rgb = [0u8; 3];
        for (i, slot) in rgb.iter_mut().enumerate() {
            *slot = if digits.len() == 3 {
                u8::from_str_radix(&digits[i..i + 1], 16).ok()? * 17
            } else {
                u8::from_str_radix(&digits[i * 2..i * 2 + 2], 16).ok()?
            };
        }
        Some(rgb)
    }
    fn luminance(rgb: [u8; 3]) -> f64 {
        let linear = |byte: u8| {
            let c = f64::from(byte) / 255.0;
            if c <= 0.03928 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * linear(rgb[0]) + 0.7152 * linear(rgb[1]) + 0.0722 * linear(rgb[2])
    }
    let mut parts = query.split_whitespace();
    if !parts.next()?.eq_ignore_ascii_case("contrast") {
        return None;
    }
    let first = parts.next()?;
    let second = match parts.next() {
        Some(word) if word.eq_ignore_ascii_case("on") => parts.next()?,
        other => other?,
    };
    if parts.next().is_some() {
        return None;
    }
    let (a, b) = (luminance(hex_color(first)?), luminance(hex_color(second)?));
    let ratio = (a.max(b) + 0.05) / (a.min(b) + 0.05);
    // Verdicts read the unrounded ratio: 4.478 rounds to 4.48
    // and still fails the 4.5 line it sits under.
    let verdict = if ratio >= 7.0 {
        "passes AAA text"
    } else if ratio >= 4.5 {
        "passes AA text, AAA large text"
    } else if ratio >= 3.0 {
        "passes AA large text only"
    } else {
        "too low for text"
    };
    Some(Answer {
        text: format!("{ratio:.2}:1"),
        detail: format!("{} \u{b7} {verdict}", normalized(query)),
    })
}

/// `http 404` / `status 429` / `http not found`: the registered
/// name and class of an HTTP status code, read locally. An
/// unrecognized code inside 100-599 is not invented a name: it
/// reads as its class (an unknown 471 is a 400-class error),
/// which is how a client that does not know it must treat it.
fn try_http_status(query: &str) -> Option<Answer> {
    const CODES: &[(u16, &str, &str)] = &[
        (
            100,
            "Continue",
            "the server is ready for the rest of the request",
        ),
        (
            101,
            "Switching Protocols",
            "the connection changes protocol",
        ),
        (102, "Processing", "the server is still working on it"),
        (
            103,
            "Early Hints",
            "preliminary headers before the final response",
        ),
        (200, "OK", "the request succeeded"),
        (201, "Created", "a new resource was created"),
        (202, "Accepted", "accepted for processing, not finished yet"),
        (
            203,
            "Non-Authoritative Information",
            "metadata changed by an intermediary",
        ),
        (204, "No Content", "succeeded with no response body"),
        (205, "Reset Content", "succeeded; reset the document view"),
        (206, "Partial Content", "the requested byte range"),
        (207, "Multi-Status", "several results in one response"),
        (
            208,
            "Already Reported",
            "already listed earlier in the response",
        ),
        (226, "IM Used", "the result of instance manipulations"),
        (
            300,
            "Multiple Choices",
            "more than one representation to pick from",
        ),
        (301, "Moved Permanently", "a permanent new address"),
        (302, "Found", "temporarily at another address"),
        (303, "See Other", "fetch the other address with GET"),
        (304, "Not Modified", "the cached copy is still valid"),
        (305, "Use Proxy", "obsolete; do not use"),
        (
            307,
            "Temporary Redirect",
            "temporarily elsewhere, method and body kept",
        ),
        (
            308,
            "Permanent Redirect",
            "permanently elsewhere, method and body kept",
        ),
        (400, "Bad Request", "the request itself is malformed"),
        (401, "Unauthorized", "authentication is missing or invalid"),
        (402, "Payment Required", "reserved for future use"),
        (403, "Forbidden", "understood, but refused"),
        (404, "Not Found", "no such resource, or not disclosed"),
        (
            405,
            "Method Not Allowed",
            "the method is not supported here",
        ),
        (
            406,
            "Not Acceptable",
            "no representation matches what was asked for",
        ),
        (
            407,
            "Proxy Authentication Required",
            "authenticate with the proxy first",
        ),
        (
            408,
            "Request Timeout",
            "the request took too long to arrive",
        ),
        (409, "Conflict", "conflicts with the current state"),
        (410, "Gone", "removed for good"),
        (
            411,
            "Length Required",
            "a Content-Length header is required",
        ),
        (
            412,
            "Precondition Failed",
            "a stated precondition did not hold",
        ),
        (413, "Content Too Large", "the request body is too large"),
        (414, "URI Too Long", "the address is too long to process"),
        (
            415,
            "Unsupported Media Type",
            "the body format is not supported",
        ),
        (
            416,
            "Range Not Satisfiable",
            "the requested range cannot be served",
        ),
        (417, "Expectation Failed", "the Expect header cannot be met"),
        (418, "I'm a teapot", "a joke code, not a real error"),
        (
            421,
            "Misdirected Request",
            "sent to a server that cannot answer for it",
        ),
        (
            422,
            "Unprocessable Content",
            "well-formed, but semantically invalid",
        ),
        (423, "Locked", "the resource is locked"),
        (
            424,
            "Failed Dependency",
            "an earlier request it depends on failed",
        ),
        (
            425,
            "Too Early",
            "the server will not risk replaying it yet",
        ),
        (426, "Upgrade Required", "switch protocol first"),
        (
            428,
            "Precondition Required",
            "the request must be conditional",
        ),
        (429, "Too Many Requests", "rate limited; slow down"),
        (
            431,
            "Request Header Fields Too Large",
            "the headers are too large",
        ),
        (
            451,
            "Unavailable For Legal Reasons",
            "blocked for legal reasons",
        ),
        (500, "Internal Server Error", "an unexpected server fault"),
        (501, "Not Implemented", "the server does not support this"),
        (502, "Bad Gateway", "an invalid response from upstream"),
        (503, "Service Unavailable", "temporarily unable to serve"),
        (504, "Gateway Timeout", "upstream did not answer in time"),
        (
            505,
            "HTTP Version Not Supported",
            "that HTTP version is not supported",
        ),
        (
            506,
            "Variant Also Negotiates",
            "a server configuration error",
        ),
        (
            507,
            "Insufficient Storage",
            "not enough storage to complete it",
        ),
        (508, "Loop Detected", "an endless loop was detected"),
        (510, "Not Extended", "a required extension is missing"),
        (
            511,
            "Network Authentication Required",
            "sign in to the network first",
        ),
    ];
    fn class(code: u16) -> &'static str {
        match code / 100 {
            1 => "informational",
            2 => "successful",
            3 => "redirection",
            4 => "client error",
            _ => "server error",
        }
    }
    let mut parts = query.split_whitespace();
    let keyword = parts.next()?;
    if !keyword.eq_ignore_ascii_case("http") && !keyword.eq_ignore_ascii_case("status") {
        return None;
    }
    let mut rest: Vec<&str> = parts.collect();
    if keyword.eq_ignore_ascii_case("http")
        && rest
            .first()
            .is_some_and(|w| w.eq_ignore_ascii_case("status"))
    {
        rest.remove(0);
    }
    if rest.is_empty() {
        return None;
    }
    let joined = rest.join(" ");
    // By number: exactly three digits inside 100-599.
    if joined.len() == 3 && joined.bytes().all(|b| b.is_ascii_digit()) {
        let code: u16 = joined.parse().ok()?;
        if !(100..=599).contains(&code) {
            return None;
        }
        return Some(match CODES.iter().find(|(c, _, _)| *c == code) {
            Some((_, name, gloss)) => Answer {
                text: format!("{code} {name}"),
                detail: format!(
                    "{} \u{b7} {} \u{b7} {gloss}",
                    normalized(query),
                    class(code)
                ),
            },
            None => Answer {
                text: format!("{code} Unrecognized"),
                detail: format!(
                    "{} \u{b7} {} \u{b7} no registered name; treat it as {}",
                    normalized(query),
                    class(code),
                    code / 100 * 100
                ),
            },
        });
    }
    // By name: exact words, case and punctuation aside.
    let fold = |text: &str| {
        text.chars()
            .filter(|c| c.is_alphanumeric() || c.is_whitespace())
            .collect::<String>()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase()
    };
    let wanted = fold(&joined);
    let (code, name, gloss) = CODES.iter().find(|(_, name, _)| fold(name) == wanted)?;
    Some(Answer {
        text: format!("{code} {name}"),
        detail: format!(
            "{} \u{b7} {} \u{b7} {gloss}",
            normalized(query),
            class(*code)
        ),
    })
}

/// `port 443` / `port https`: a short list of common services,
/// read locally. A port outside the list answers with its
/// range only; the full registry runs to thousands of entries,
/// so claiming "unassigned" from a short list would be wrong.
fn try_port(query: &str) -> Option<Answer> {
    // (port, service name, display, gloss)
    const PORTS: &[(u16, &str, &str, &str)] = &[
        (0, "reserved", "Reserved", "never a real endpoint"),
        (20, "ftp-data", "FTP data", "file transfer data channel"),
        (21, "ftp", "FTP", "file transfer control"),
        (22, "ssh", "SSH", "secure shell and file copy"),
        (23, "telnet", "Telnet", "plain-text remote login"),
        (25, "smtp", "SMTP", "mail relay between servers"),
        (53, "dns", "DNS", "name lookups, UDP and TCP"),
        (67, "dhcp", "DHCP server", "hands out network addresses"),
        (
            68,
            "dhcp-client",
            "DHCP client",
            "asks for a network address",
        ),
        (69, "tftp", "TFTP", "simple file transfer, UDP"),
        (80, "http", "HTTP", "plain web traffic"),
        (110, "pop3", "POP3", "downloading mail"),
        (123, "ntp", "NTP", "clock sync, UDP"),
        (143, "imap", "IMAP", "mail kept on the server"),
        (161, "snmp", "SNMP", "device monitoring, UDP"),
        (179, "bgp", "BGP", "internet routing between networks"),
        (389, "ldap", "LDAP", "directory lookups"),
        (443, "https", "HTTPS", "encrypted web traffic"),
        (445, "smb", "SMB", "Windows file sharing"),
        (
            465,
            "submissions",
            "Mail submission (TLS)",
            "sending mail, encrypted",
        ),
        (
            587,
            "submission",
            "Mail submission",
            "sending mail from an app",
        ),
        (631, "ipp", "IPP", "printing over the network"),
        (636, "ldaps", "LDAPS", "directory lookups, encrypted"),
        (993, "imaps", "IMAPS", "mail on the server, encrypted"),
        (995, "pop3s", "POP3S", "downloading mail, encrypted"),
        (1080, "socks", "SOCKS", "proxy connections"),
        (1194, "openvpn", "OpenVPN", "VPN tunnel"),
        (1433, "mssql", "SQL Server", "database connections"),
        (1521, "oracle", "Oracle Database", "database connections"),
        (1723, "pptp", "PPTP", "older VPN tunnel"),
        (1883, "mqtt", "MQTT", "small-device messaging"),
        (2049, "nfs", "NFS", "network file sharing"),
        (3306, "mysql", "MySQL", "database connections"),
        (3389, "rdp", "Remote Desktop", "Windows remote screen"),
        (5060, "sip", "SIP", "voice call setup"),
        (5222, "xmpp", "XMPP", "chat client connections"),
        (5432, "postgresql", "PostgreSQL", "database connections"),
        (5672, "amqp", "AMQP", "message queues"),
        (5900, "vnc", "VNC", "remote screen"),
        (6379, "redis", "Redis", "in-memory data store"),
        (6667, "irc", "IRC", "chat networks"),
        (
            8008,
            "http-alt",
            "HTTP alternate",
            "web traffic on a second port",
        ),
        (
            8080,
            "http-proxy",
            "HTTP proxy / alternate",
            "web proxy and dev servers",
        ),
        (
            8443,
            "https-alt",
            "HTTPS alternate",
            "encrypted web on a second port",
        ),
        (
            8883,
            "mqtts",
            "MQTT over TLS",
            "small-device messaging, encrypted",
        ),
        (11211, "memcached", "Memcached", "in-memory cache"),
        (27017, "mongodb", "MongoDB", "database connections"),
    ];
    fn range(port: u16) -> &'static str {
        match port {
            0..=1023 => "system port (0\u{2013}1023)",
            1024..=49151 => "user port (1024\u{2013}49151)",
            _ => "dynamic/private port (49152\u{2013}65535), never assigned",
        }
    }
    let mut parts = query.split_whitespace();
    if !parts.next()?.eq_ignore_ascii_case("port") {
        return None;
    }
    let rest: Vec<&str> = parts.collect();
    if rest.len() != 1 {
        return None;
    }
    let wanted = rest[0];
    // By number: plain digits, no leading zero, inside 0-65535.
    if wanted.bytes().all(|b| b.is_ascii_digit()) && (wanted.len() == 1 || !wanted.starts_with('0'))
    {
        let port: u32 = wanted.parse().ok()?;
        if port > 65535 {
            return None;
        }
        let port = port as u16;
        return Some(match PORTS.iter().find(|(p, _, _, _)| *p == port) {
            Some((_, _, display, gloss)) => Answer {
                text: format!("{port} {display}"),
                detail: format!(
                    "{} \u{b7} {} \u{b7} {gloss}",
                    normalized(query),
                    range(port)
                ),
            },
            None => Answer {
                text: format!("{port} ({})", range(port)),
                detail: format!(
                    "{} \u{b7} no common service on this port in Pico's short list",
                    normalized(query)
                ),
            },
        });
    }
    // By service name, case aside.
    let (port, _, display, gloss) = PORTS
        .iter()
        .find(|(_, name, _, _)| name.eq_ignore_ascii_case(wanted))?;
    Some(Answer {
        text: format!("{port} {display}"),
        detail: format!(
            "{} \u{b7} {} \u{b7} {gloss}",
            normalized(query),
            range(*port)
        ),
    })
}

fn try_mime(query: &str) -> Option<Answer> {
    // (extensions, media type, gloss) — a short list of the
    // types a dev server or an upload actually sends.
    const TYPES: &[(&[&str], &str, &str)] = &[
        (&["html", "htm"], "text/html", "web page"),
        (&["css"], "text/css", "stylesheet"),
        (&["js", "mjs"], "text/javascript", "script or module"),
        (&["json"], "application/json", "JSON data"),
        (&["xml"], "application/xml", "XML data"),
        (&["txt"], "text/plain", "plain text"),
        (&["csv"], "text/csv", "comma-separated values"),
        (&["md"], "text/markdown", "Markdown text"),
        (&["yaml", "yml"], "application/yaml", "YAML data"),
        (&["wasm"], "application/wasm", "WebAssembly module"),
        (
            &["webmanifest"],
            "application/manifest+json",
            "web app manifest",
        ),
        (&["png"], "image/png", "PNG image"),
        (&["jpg", "jpeg"], "image/jpeg", "JPEG image"),
        (&["gif"], "image/gif", "GIF image"),
        (&["webp"], "image/webp", "WebP image"),
        (&["avif"], "image/avif", "AVIF image"),
        (&["svg"], "image/svg+xml", "SVG image"),
        (&["bmp"], "image/bmp", "bitmap image"),
        (&["mp3"], "audio/mpeg", "MP3 audio"),
        (&["wav"], "audio/wav", "WAVE audio"),
        (&["ogg"], "audio/ogg", "Ogg audio"),
        (&["flac"], "audio/flac", "FLAC audio"),
        (&["mp4"], "video/mp4", "MP4 video"),
        (&["webm"], "video/webm", "WebM video"),
        (&["mov"], "video/quicktime", "MOV video"),
        (&["woff"], "font/woff", "WOFF font"),
        (&["woff2"], "font/woff2", "WOFF2 font"),
        (&["ttf"], "font/ttf", "TrueType font"),
        (&["otf"], "font/otf", "OpenType font"),
        (&["pdf"], "application/pdf", "PDF document"),
        (&["zip"], "application/zip", "ZIP archive"),
        (&["gz"], "application/gzip", "gzip archive"),
        (&["tar"], "application/x-tar", "tar archive"),
        (&["7z"], "application/x-7z-compressed", "7z archive"),
        (&["rar"], "application/vnd.rar", "RAR archive"),
        (&["epub"], "application/epub+zip", "e-book"),
        (&["ics"], "text/calendar", "calendar invite"),
        (
            &["bin"],
            "application/octet-stream",
            "arbitrary binary data",
        ),
    ];
    let mut parts = query.split_whitespace();
    if !parts.next()?.eq_ignore_ascii_case("mime") {
        return None;
    }
    let rest: Vec<&str> = parts.collect();
    if rest.len() != 1 {
        return None;
    }
    let wanted = rest[0];
    // By media type, parameters (`; charset=...`) aside: answer
    // the extensions that carry it.
    if wanted.contains('/') {
        let base = wanted.split(';').next()?.trim();
        let (exts, mime, gloss) = TYPES
            .iter()
            .find(|(_, mime, _)| mime.eq_ignore_ascii_case(base))?;
        let dotted: Vec<String> = exts.iter().map(|e| format!(".{e}")).collect();
        return Some(Answer {
            text: dotted.join(", "),
            detail: format!("{} \u{b7} {mime} \u{b7} {gloss}", normalized(query)),
        });
    }
    // By extension, with or without the dot, or by file name
    // (`report.pdf` reads its last extension).
    let ext = wanted.rsplit('.').next()?.to_ascii_lowercase();
    if ext.is_empty() || !ext.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return None;
    }
    let (_, mime, gloss) = TYPES
        .iter()
        .find(|(exts, _, _)| exts.contains(&ext.as_str()))?;
    Some(Answer {
        text: (*mime).to_string(),
        detail: format!("{} \u{b7} .{ext} \u{b7} {gloss}", normalized(query)),
    })
}

fn try_aspect(query: &str) -> Option<Answer> {
    fn gcd(mut a: u64, mut b: u64) -> u64 {
        while b != 0 {
            (a, b) = (b, a % b);
        }
        a
    }
    // A plain positive whole number, no leading zero, capped so
    // a scaled side always fits comfortably.
    fn side(text: &str) -> Option<u64> {
        if text.is_empty()
            || !text.bytes().all(|b| b.is_ascii_digit())
            || (text.len() > 1 && text.starts_with('0'))
        {
            return None;
        }
        let value: u64 = text.parse().ok()?;
        (1..=1_000_000).contains(&value).then_some(value)
    }
    // `1920x1080`, `1920×1080`, `1920*1080` or `16:9` / `16/9`.
    fn pair(text: &str) -> Option<(u64, u64)> {
        let (w, h) = text.split_once(['x', 'X', '\u{d7}', '*', ':', '/'])?;
        Some((side(w.trim())?, side(h.trim())?))
    }
    fn decimal(w: u64, h: u64) -> String {
        let text = format!("{:.4}", w as f64 / h as f64);
        text.trim_end_matches('0').trim_end_matches('.').to_string()
    }
    let parts: Vec<&str> = query.split_whitespace().collect();
    let keyword = parts.first()?;
    if !["aspect", "aspect-ratio", "ratio"]
        .iter()
        .any(|k| keyword.eq_ignore_ascii_case(k))
    {
        return None;
    }
    // Dimensions (or a ratio) alone: the reduced ratio.
    let dims = match parts.len() {
        2 => pair(parts[1]),
        // `aspect 1920 x 1080`, spaces around the separator.
        4 if ["x", "X", "\u{d7}", "*", ":", "/"].contains(&parts[2]) => {
            Some((side(parts[1])?, side(parts[3])?))
        }
        _ => None,
    };
    if let Some((w, h)) = dims {
        let g = gcd(w, h);
        let shape = match w.cmp(&h) {
            std::cmp::Ordering::Greater => "landscape",
            std::cmp::Ordering::Less => "portrait",
            std::cmp::Ordering::Equal => "square",
        };
        return Some(Answer {
            text: format!("{}:{}", w / g, h / g),
            detail: format!(
                "{} \u{b7} {}:1 \u{b7} {shape}",
                normalized(query),
                decimal(w, h)
            ),
        });
    }
    // A ratio plus one known side: the full size.
    if parts.len() == 4 {
        let (rw, rh) = pair(parts[1])?;
        let known = side(parts[3])?;
        let g = gcd(rw, rh);
        let (rw, rh) = (rw / g, rh / g);
        // Exact when the known side divides evenly; otherwise
        // the other side rounds to the nearest whole number.
        let (w, h, exact) = if parts[2].eq_ignore_ascii_case("width") {
            let num = known.checked_mul(rh)?;
            (known, (num + rw / 2) / rw, num % rw == 0)
        } else if parts[2].eq_ignore_ascii_case("height") {
            let num = known.checked_mul(rw)?;
            ((num + rh / 2) / rh, known, num % rh == 0)
        } else {
            return None;
        };
        if w == 0 || h == 0 {
            return None;
        }
        return Some(Answer {
            text: format!("{w}\u{d7}{h}"),
            detail: format!(
                "{} \u{b7} {rw}:{rh}{}",
                normalized(query),
                if exact { "" } else { " \u{b7} rounded" }
            ),
        });
    }
    None
}

fn try_semver(query: &str) -> Option<Answer> {
    // (core numbers as text, prerelease identifiers, build text)
    type Version<'a> = ([&'a str; 3], Vec<&'a str>, Option<&'a str>);
    fn numeric(text: &str) -> bool {
        !text.is_empty()
            && text.bytes().all(|b| b.is_ascii_digit())
            && (text.len() == 1 || !text.starts_with('0'))
    }
    fn parse(text: &str) -> Option<Version<'_>> {
        let text = text.strip_prefix(['v', 'V']).unwrap_or(text);
        let (rest, build) = match text.split_once('+') {
            Some((rest, build)) => (rest, Some(build)),
            None => (text, None),
        };
        if let Some(build) = build {
            // Build identifiers: alphanumerics and hyphens,
            // never empty; leading zeroes are allowed here.
            if build.split('.').any(|id| {
                id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            }) {
                return None;
            }
        }
        let (core, pre) = match rest.split_once('-') {
            Some((core, pre)) => (core, Some(pre)),
            None => (rest, None),
        };
        let mut parts = core.split('.');
        let core = [parts.next()?, parts.next()?, parts.next()?];
        if parts.next().is_some() || !core.iter().all(|n| numeric(n)) {
            return None;
        }
        let pre: Vec<&str> = match pre {
            None => Vec::new(),
            Some(pre) => {
                let ids: Vec<&str> = pre.split('.').collect();
                // A purely numeric prerelease identifier also
                // forbids leading zeroes.
                if ids.iter().any(|id| {
                    id.is_empty()
                        || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                        || (id.bytes().all(|b| b.is_ascii_digit()) && !numeric(id))
                }) {
                    return None;
                }
                ids
            }
        };
        Some((core, pre, build))
    }
    // Numeric text without leading zeroes compares by length,
    // then lexically, so huge numbers never overflow.
    fn cmp_numeric(a: &str, b: &str) -> std::cmp::Ordering {
        a.len().cmp(&b.len()).then_with(|| a.cmp(b))
    }
    fn precedence(a: &Version, b: &Version) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        for (x, y) in a.0.iter().zip(b.0.iter()) {
            match cmp_numeric(x, y) {
                Ordering::Equal => {}
                other => return other,
            }
        }
        // A prerelease precedes the same normal version.
        match (a.1.is_empty(), b.1.is_empty()) {
            (true, true) => return Ordering::Equal,
            (true, false) => return Ordering::Greater,
            (false, true) => return Ordering::Less,
            (false, false) => {}
        }
        for (x, y) in a.1.iter().zip(b.1.iter()) {
            let x_num = x.bytes().all(|c| c.is_ascii_digit());
            let y_num = y.bytes().all(|c| c.is_ascii_digit());
            let order = match (x_num, y_num) {
                (true, true) => cmp_numeric(x, y),
                // Numeric identifiers precede alphanumeric ones.
                (true, false) => Ordering::Less,
                (false, true) => Ordering::Greater,
                (false, false) => x.cmp(y),
            };
            if order != Ordering::Equal {
                return order;
            }
        }
        // All equal so far: the larger set is newer.
        a.1.len().cmp(&b.1.len())
    }
    // A dependency range (`^1.2.3`, `~0.2`, `1.2.x`, `>=1.2.3`)
    // read as the explicit bounds it admits. Caret fixes the
    // leftmost non-zero component, so 0.x narrows hard; tilde
    // holds the minor when one is named. Compound, hyphen and
    // `||` ranges stay searches.
    fn range(query: &str, token: &str) -> Option<Answer> {
        fn inc(text: &str) -> String {
            let mut digits: Vec<u8> = text.bytes().collect();
            for digit in digits.iter_mut().rev() {
                if *digit == b'9' {
                    *digit = b'0';
                } else {
                    *digit += 1;
                    return String::from_utf8(digits).unwrap_or_default();
                }
            }
            format!("1{}", String::from_utf8(digits).unwrap_or_default())
        }
        let (op, rest) = ["^", "~", ">=", "<=", ">", "<", "="]
            .iter()
            .find_map(|op| token.strip_prefix(op).map(|rest| (*op, rest)))
            .unwrap_or(("", token));
        if rest.contains('+') {
            return None;
        }
        let (core_text, pre) = match rest.split_once('-') {
            Some((core, pre)) => (core, Some(pre)),
            None => (rest, None),
        };
        let fields: Vec<&str> = core_text.split('.').collect();
        if fields.len() > 3 {
            return None;
        }
        let wild = |f: &str| matches!(f, "x" | "X" | "*");
        // Specified numeric components before any wildcard.
        let mut nums: Vec<&str> = Vec::new();
        for field in &fields {
            if wild(field) {
                break;
            }
            if !numeric(field) {
                return None;
            }
            nums.push(field);
        }
        let has_wild = nums.len() < fields.len();
        if has_wild && fields[nums.len()..].iter().any(|f| !wild(f)) {
            return None;
        }
        if pre.is_some() && (nums.len() != 3 || has_wild) {
            return None;
        }
        if let Some(pre) = pre {
            // Reuse the full-version parser for prerelease shape.
            parse(rest)?;
            let _ = pre;
        }
        let at = |i: usize| nums.get(i).copied().unwrap_or("0");
        let lower = match pre {
            Some(pre) => format!("{}.{}.{}-{pre}", at(0), at(1), at(2)),
            None => format!("{}.{}.{}", at(0), at(1), at(2)),
        };
        let note = if pre.is_some() {
            "prereleases only of that same version"
        } else {
            "prereleases excluded"
        };
        let answer = |text: String| {
            Some(Answer {
                text,
                detail: format!("{} \u{b7} range \u{b7} {note}", normalized(query)),
            })
        };
        match op {
            "" if has_wild || nums.is_empty() => {
                if nums.is_empty() {
                    return answer("any version".to_string());
                }
                let upper = if nums.len() == 1 {
                    format!("{}.0.0", inc(at(0)))
                } else {
                    format!("{}.{}.0", at(0), inc(at(1)))
                };
                answer(format!(">={lower} <{upper}"))
            }
            "^" | "~" => {
                if nums.is_empty() {
                    return None;
                }
                let upper = if op == "~" && nums.len() > 1 {
                    format!("{}.{}.0", at(0), inc(at(1)))
                } else if at(0) != "0" || nums.len() == 1 {
                    format!("{}.0.0", inc(at(0)))
                } else if at(1) != "0" || nums.len() == 2 {
                    format!("0.{}.0", inc(at(1)))
                } else {
                    format!("0.0.{}", inc(at(2)))
                };
                answer(format!(">={lower} <{upper}"))
            }
            ">=" | "<=" | ">" | "<" | "=" => {
                if nums.len() != 3 || has_wild {
                    return None;
                }
                if op == "=" {
                    answer(format!("exactly {lower}"))
                } else {
                    answer(format!("{op}{lower}"))
                }
            }
            _ => None,
        }
    }
    let parts: Vec<&str> = query.split_whitespace().collect();
    if !parts.first()?.eq_ignore_ascii_case("semver") {
        return None;
    }
    let shown = |v: &str| v.strip_prefix(['v', 'V']).unwrap_or(v).to_string();
    match parts.len() {
        2 => {
            if let Some(answer) = range(query, parts[1]) {
                return Some(answer);
            }
            let (core, pre, build) = parse(parts[1])?;
            let mut detail = format!("{} \u{b7} valid semantic version", normalized(query));
            if core[0] == "0" {
                detail.push_str(" \u{b7} 0.x: anything may change");
            }
            if !pre.is_empty() {
                detail.push_str(&format!(
                    " \u{b7} prerelease {} (before {}.{}.{})",
                    pre.join("."),
                    core[0],
                    core[1],
                    core[2]
                ));
            }
            if let Some(build) = build {
                detail.push_str(&format!(" \u{b7} build {build} (ignored in precedence)"));
            }
            Some(Answer {
                text: format!("major {}, minor {}, patch {}", core[0], core[1], core[2]),
                detail,
            })
        }
        3 | 4 => {
            let (a_text, b_text) = if parts.len() == 3 {
                (parts[1], parts[2])
            } else if parts[2].eq_ignore_ascii_case("vs") {
                (parts[1], parts[3])
            } else {
                return None;
            };
            let a = parse(a_text)?;
            let b = parse(b_text)?;
            let text = match precedence(&a, &b) {
                std::cmp::Ordering::Greater => format!("{} is newer", shown(a_text)),
                std::cmp::Ordering::Less => format!("{} is newer", shown(b_text)),
                std::cmp::Ordering::Equal => "same precedence".to_string(),
            };
            Some(Answer {
                text,
                detail: format!("{} \u{b7} build metadata ignored", normalized(query)),
            })
        }
        _ => None,
    }
}

fn try_duration(query: &str) -> Option<Answer> {
    // Ten years of seconds: past that a duration is a typo,
    // not a length anyone is converting.
    const MAX_SECONDS: u64 = 3660 * 86_400;
    fn number(text: &str) -> Option<u64> {
        if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        text.parse().ok()
    }
    // One descending run of `<count><unit>` parts (d, h, m, s),
    // each unit at most once: the plain `1h30m` form, and the
    // time part of the ISO form after its `T`.
    fn units(text: &str, allowed: &[u8]) -> Option<u64> {
        let bytes = text.as_bytes();
        let (mut at, mut total, mut last) = (0usize, 0u64, 0usize);
        let mut seen = false;
        while at < bytes.len() {
            while at < bytes.len() && bytes[at] == b' ' {
                at += 1;
            }
            if at >= bytes.len() {
                break;
            }
            let start = at;
            while at < bytes.len() && bytes[at].is_ascii_digit() {
                at += 1;
            }
            let count = number(&text[start..at])?;
            let unit = *bytes.get(at)?;
            let rank = allowed
                .iter()
                .position(|u| *u == unit.to_ascii_lowercase())?;
            if seen && rank <= last {
                return None;
            }
            last = rank;
            seen = true;
            at += 1;
            let scale = match unit.to_ascii_lowercase() {
                b'd' => 86_400,
                b'h' => 3_600,
                b'm' => 60,
                _ => 1,
            };
            total = total.checked_add(count.checked_mul(scale)?)?;
            if total > MAX_SECONDS {
                return None;
            }
        }
        seen.then_some(total)
    }
    fn parse(text: &str) -> Option<(u64, bool)> {
        // Plain seconds: the one form answered as a clock.
        if let Some(seconds) = number(text) {
            return (seconds <= MAX_SECONDS).then_some((seconds, true));
        }
        // Clock form: `M:SS` or `H:MM:SS`, the parts after the
        // first exactly two digits and under 60.
        if text.contains(':') {
            let parts: Vec<&str> = text.split(':').collect();
            if parts.len() > 3 {
                return None;
            }
            let mut total = number(parts[0])?;
            for part in &parts[1..] {
                if part.len() != 2 {
                    return None;
                }
                let value = number(part)?;
                if value >= 60 {
                    return None;
                }
                total = total.checked_mul(60)?.checked_add(value)?;
            }
            return (total <= MAX_SECONDS).then_some((total, false));
        }
        // ISO 8601: `P` then optional days, then `T` before the
        // hour/minute/second parts. Years, months and weeks
        // have no fixed length, so they stay a search; the `M`
        // before a `T` is a month, never minutes.
        if text.len() > 1 && text.as_bytes()[0].eq_ignore_ascii_case(&b'p') {
            let body = &text[1..];
            let (date, time) = match body.split_once(['t', 'T']) {
                Some((date, time)) => (date, Some(time)),
                None => (body, None),
            };
            let mut total = if date.is_empty() {
                0
            } else {
                units(date, b"d")?
            };
            match time {
                Some(time) => total = total.checked_add(units(time, b"hms")?)?,
                None if date.is_empty() => return None,
                None => {}
            }
            return (total <= MAX_SECONDS).then_some((total, false));
        }
        units(text, b"dhms").map(|total| (total, false))
    }
    let (keyword, rest) = query.split_once(char::is_whitespace)?;
    if !keyword.eq_ignore_ascii_case("duration") {
        return None;
    }
    let (total, plain_seconds) = parse(rest.trim())?;
    let (days, hours, minutes, seconds) = (
        total / 86_400,
        total % 86_400 / 3_600,
        total % 3_600 / 60,
        total % 60,
    );
    let clock = if total >= 3_600 {
        format!("{}:{minutes:02}:{seconds:02}", total / 3_600)
    } else {
        format!("{}:{seconds:02}", total / 60)
    };
    let mut human = String::new();
    for (value, unit) in [(days, 'd'), (hours, 'h'), (minutes, 'm'), (seconds, 's')] {
        if value > 0 {
            if !human.is_empty() {
                human.push(' ');
            }
            human.push_str(&format!("{value}{unit}"));
        }
    }
    if human.is_empty() {
        human.push_str("0s");
    }
    let mut iso = String::from("P");
    if days > 0 {
        iso.push_str(&format!("{days}D"));
    }
    if hours > 0 || minutes > 0 || seconds > 0 || days == 0 {
        iso.push('T');
        for (value, unit) in [(hours, 'H'), (minutes, 'M'), (seconds, 'S')] {
            if value > 0 || (total == 0 && unit == 'S') {
                iso.push_str(&format!("{value}{unit}"));
            }
        }
    }
    Some(if plain_seconds {
        Answer {
            text: clock,
            detail: format!("{} \u{b7} {human} \u{b7} {iso}", normalized(query)),
        }
    } else {
        Answer {
            text: format!("{total} second{}", if total == 1 { "" } else { "s" }),
            detail: format!(
                "{} \u{b7} {clock} \u{b7} {human} \u{b7} {iso}",
                normalized(query)
            ),
        }
    })
}

/// Roman numerals both ways: `roman 2026` answers `MMXXVI`,
/// `roman MMXXVI` answers `2026`. Standard forms only, 1 to
/// 3999: the six subtractive pairs (IV, IX, XL, XC, CD, CM),
/// I/X/C/M repeated at most three times, V/L/D never repeated.
/// A numeral is accepted only when re-encoding its value
/// reproduces it exactly, so every non-standard spelling
/// (IIII, IL, VV, IXIX) stays a search instead of being
/// guessed at. Keyword required; case-insensitive.
fn try_roman(query: &str) -> Option<Answer> {
    const TABLE: [(u32, &str); 13] = [
        (1000, "M"),
        (900, "CM"),
        (500, "D"),
        (400, "CD"),
        (100, "C"),
        (90, "XC"),
        (50, "L"),
        (40, "XL"),
        (10, "X"),
        (9, "IX"),
        (5, "V"),
        (4, "IV"),
        (1, "I"),
    ];
    fn encode(mut value: u32) -> String {
        let mut out = String::new();
        for (amount, symbol) in TABLE {
            while value >= amount {
                out.push_str(symbol);
                value -= amount;
            }
        }
        out
    }
    let (keyword, rest) = query.split_once(char::is_whitespace)?;
    if !keyword.eq_ignore_ascii_case("roman") {
        return None;
    }
    let rest = rest.trim();
    if rest.is_empty() || rest.split_whitespace().count() != 1 {
        return None;
    }
    if rest.bytes().all(|b| b.is_ascii_digit()) {
        if rest.len() > 1 && rest.starts_with('0') {
            return None;
        }
        let value: u32 = rest.parse().ok()?;
        if !(1..=3999).contains(&value) {
            return None;
        }
        return Some(Answer {
            text: encode(value),
            detail: format!("{} \u{b7} Roman numeral", normalized(query)),
        });
    }
    let upper = rest.to_ascii_uppercase();
    if !upper
        .bytes()
        .all(|b| matches!(b, b'I' | b'V' | b'X' | b'L' | b'C' | b'D' | b'M'))
    {
        return None;
    }
    let value_of = |b: u8| match b {
        b'I' => 1,
        b'V' => 5,
        b'X' => 10,
        b'L' => 50,
        b'C' => 100,
        b'D' => 500,
        _ => 1000,
    };
    let bytes = upper.as_bytes();
    let mut value: i64 = 0;
    for (i, &b) in bytes.iter().enumerate() {
        let current = value_of(b);
        if bytes
            .get(i + 1)
            .is_some_and(|&next| value_of(next) > current)
        {
            value -= current;
        } else {
            value += current;
        }
    }
    if !(1..=3999).contains(&value) || encode(value as u32) != upper {
        return None;
    }
    Some(Answer {
        text: value.to_string(),
        detail: format!("{} \u{b7} Roman numeral", normalized(query)),
    })
}

/// `count <text>`: words and characters, read locally.
/// Characters are Unicode code points; the detail row also
/// names the UTF-16 unit count (what a browser form limit
/// measures) and the UTF-8 byte count (what storage takes),
/// since the three disagree for emoji and accented text.
/// No grapheme claim: a joined emoji is several code points
/// here, and the row says so by naming its unit. Keyword
/// required (`count` or `words`); the text is never echoed.
fn try_count(query: &str) -> Option<Answer> {
    const MAX_COUNT_CHARS: usize = 10_000;
    let (keyword, rest) = query.split_once(char::is_whitespace)?;
    if !keyword.eq_ignore_ascii_case("count") && !keyword.eq_ignore_ascii_case("words") {
        return None;
    }
    let text = rest.trim();
    if text.is_empty() || text.chars().count() > MAX_COUNT_CHARS {
        return None;
    }
    let words = text.split_whitespace().count();
    let points = text.chars().count();
    let no_spaces = text.chars().filter(|c| !c.is_whitespace()).count();
    let utf16 = text.chars().map(char::len_utf16).sum::<usize>();
    let bytes = text.len();
    let plural = |n: usize, one: &str, many: &str| {
        if n == 1 {
            format!("{n} {one}")
        } else {
            format!("{n} {many}")
        }
    };
    Some(Answer {
        text: format!(
            "{} \u{b7} {}",
            plural(words, "word", "words"),
            plural(points, "character", "characters")
        ),
        detail: format!(
            "{} ({} without spaces) \u{b7} {} \u{b7} {}",
            plural(points, "code point", "code points"),
            no_spaces,
            plural(utf16, "UTF-16 unit", "UTF-16 units"),
            plural(bytes, "UTF-8 byte", "UTF-8 bytes")
        ),
    })
}

/// `case <name>`: the name in the five common identifier
/// styles. Conversion splits the name into words first —
/// spaces, underscores, hyphens and dots separate, a capital
/// after a lowercase letter or digit starts a word, and a
/// capital run gives its last capital to the next word
/// (`XMLHttp` is XML + Http) — then joins them the way each
/// style wants: camelCase (first word lowercase), PascalCase
/// (every word capitalized), snake_case, kebab-case and
/// SCREAMING_SNAKE_CASE. A style name first (`case snake
/// maxRetryCount`) makes that form the answer Enter copies;
/// without one camelCase is. Acronyms are not preserved
/// (`userID` reads as user + Id), and anything that is not
/// letters, digits and separators stays a search.
fn try_case(query: &str) -> Option<Answer> {
    let (keyword, rest) = query.split_once(char::is_whitespace)?;
    if !keyword.eq_ignore_ascii_case("case") {
        return None;
    }
    let mut rest = rest.trim();
    let mut wanted = 0usize;
    if let Some((style, tail)) = rest.split_once(char::is_whitespace) {
        let index = match style.to_ascii_lowercase().as_str() {
            "camel" => Some(0),
            "pascal" => Some(1),
            "snake" => Some(2),
            "kebab" => Some(3),
            "constant" | "screaming" => Some(4),
            _ => None,
        };
        if let Some(index) = index {
            wanted = index;
            rest = tail.trim();
        }
    }
    if rest.is_empty()
        || !rest
            .chars()
            .all(|c| c.is_alphanumeric() || c.is_whitespace() || matches!(c, '_' | '-' | '.'))
    {
        return None;
    }
    let chars: Vec<char> = rest.chars().collect();
    let mut words: Vec<String> = Vec::new();
    let mut word = String::new();
    for (i, &c) in chars.iter().enumerate() {
        if c.is_whitespace() || matches!(c, '_' | '-' | '.') {
            if !word.is_empty() {
                words.push(std::mem::take(&mut word));
            }
            continue;
        }
        if c.is_uppercase() && !word.is_empty() {
            let prev = chars[i - 1];
            let next_is_lower = chars.get(i + 1).is_some_and(|n| n.is_lowercase());
            if prev.is_lowercase() || prev.is_numeric() || (prev.is_uppercase() && next_is_lower) {
                words.push(std::mem::take(&mut word));
            }
        }
        word.extend(c.to_lowercase());
    }
    if !word.is_empty() {
        words.push(word);
    }
    if words.is_empty() || !words.iter().any(|w| w.chars().any(char::is_alphabetic)) {
        return None;
    }
    let capitalized = |w: &str| {
        let mut out = String::new();
        for (i, c) in w.chars().enumerate() {
            if i == 0 {
                out.extend(c.to_uppercase());
            } else {
                out.push(c);
            }
        }
        out
    };
    let forms = [
        words
            .iter()
            .enumerate()
            .map(|(i, w)| if i == 0 { w.clone() } else { capitalized(w) })
            .collect::<String>(),
        words.iter().map(|w| capitalized(w)).collect::<String>(),
        words.join("_"),
        words.join("-"),
        words.join("_").to_uppercase(),
    ];
    let labels = [
        "camelCase",
        "PascalCase",
        "snake_case",
        "kebab-case",
        "SCREAMING_SNAKE_CASE",
    ];
    let detail = forms
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != wanted)
        .map(|(i, form)| format!("{} {form}", labels[i]))
        .collect::<Vec<_>>()
        .join(" \u{b7} ");
    Some(Answer {
        text: forms[wanted].clone(),
        detail,
    })
}

/// `entropy <count> [set]`: how many bits a randomly
/// generated password of that length carries — count times
/// log2 of the set size, so each extra bit doubles the
/// guesses. Sets: printable (94, the default), alnum (62),
/// letters (52), lower/upper (26), digits (10), hex (16),
/// and words (random words from a 7,776-word list, about
/// 12.9 bits each). Length is what carries the strength;
/// the formula says nothing about a password a person made
/// up, and no real password is ever asked for — only its
/// planned length and set.
fn try_entropy(query: &str) -> Option<Answer> {
    let mut parts = query.split_whitespace();
    if !parts.next()?.eq_ignore_ascii_case("entropy") {
        return None;
    }
    let count_text = parts.next()?;
    if count_text.is_empty()
        || !count_text.bytes().all(|b| b.is_ascii_digit())
        || (count_text.len() > 1 && count_text.starts_with('0'))
    {
        return None;
    }
    let count: u32 = count_text.parse().ok()?;
    let set = parts.next().unwrap_or("printable").to_ascii_lowercase();
    if parts.next().is_some() {
        return None;
    }
    let (pool, unit, cap): (f64, &str, u32) = match set.as_str() {
        "printable" | "ascii" => (
            94.0,
            "random printable characters (94 to choose from)",
            1024,
        ),
        "alnum" | "alphanumeric" => (62.0, "random letters and digits (62 to choose from)", 1024),
        "letters" => (52.0, "random letters (52 to choose from)", 1024),
        "lower" | "lowercase" => (26.0, "random lowercase letters (26 to choose from)", 1024),
        "upper" | "uppercase" => (26.0, "random uppercase letters (26 to choose from)", 1024),
        "digits" | "numbers" => (10.0, "random digits (10 to choose from)", 1024),
        "hex" => (16.0, "random hex digits (16 to choose from)", 1024),
        "words" | "word" | "passphrase" => (7776.0, "random words from a 7,776-word list", 64),
        _ => return None,
    };
    if count == 0 || count > cap {
        return None;
    }
    let bits = f64::from(count) * pool.log2();
    Some(Answer {
        text: format!("{bits:.1} bits"),
        detail: format!(
            "{count} {unit} \u{b7} only if chosen at random \u{b7} never type a real password here"
        ),
    })
}

/// `mac <address>`: a 48-bit MAC address read locally. Colon,
/// hyphen, dotted (three groups of four) and bare spellings all
/// answer the colon form, so regrouping one spelling into
/// another needs no website; the detail row names what the two
/// low bits of the first octet say — bit 0 set is a group
/// (multicast, or broadcast when every bit is set), bit 1 set
/// is locally administered rather than a burned-in universal
/// address — plus the hyphen and dotted forms. Keyword
/// required; a mixed separator, a one-digit group, an 8-group
/// (EUI-64) value or a trailing token stays a search. No
/// vendor is named from the prefix.
fn try_mac(query: &str) -> Option<Answer> {
    let mut parts = query.split_whitespace();
    if !parts.next()?.eq_ignore_ascii_case("mac") {
        return None;
    }
    let value = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let hex: String = if value.contains(':') || value.contains('-') {
        let sep = if value.contains(':') { ':' } else { '-' };
        if value.contains(if sep == ':' { '-' } else { ':' }) {
            return None;
        }
        let groups: Vec<&str> = value.split(sep).collect();
        if groups.len() != 6 || groups.iter().any(|g| g.len() != 2) {
            return None;
        }
        groups.concat()
    } else if value.contains('.') {
        let groups: Vec<&str> = value.split('.').collect();
        if groups.len() != 3 || groups.iter().any(|g| g.len() != 4) {
            return None;
        }
        groups.concat()
    } else {
        value.to_string()
    };
    if hex.len() != 12 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let hex = hex.to_ascii_lowercase();
    let octets: Vec<&str> = (0..6).map(|i| &hex[i * 2..i * 2 + 2]).collect();
    let first = u8::from_str_radix(octets[0], 16).ok()?;
    let colon = octets.join(":");
    let hyphen = octets.join("-").to_ascii_uppercase();
    let dotted = format!(
        "{}.{}{}.{}{}",
        &hex[0..4],
        &hex[4..6],
        &hex[6..8],
        &hex[8..10],
        &hex[10..12]
    );
    let kind = if hex.bytes().all(|b| b == b'f') {
        "Broadcast \u{b7} every station on the segment".to_string()
    } else if hex.bytes().all(|b| b == b'0') {
        "All zero \u{b7} not a real interface address".to_string()
    } else {
        let group = if first & 1 == 1 {
            "Multicast"
        } else {
            "Unicast"
        };
        let admin = if first & 2 == 2 {
            "locally administered"
        } else {
            "universally administered"
        };
        if group == "Unicast" && first & 2 == 0 {
            format!(
                "{group} \u{b7} {admin} \u{b7} prefix {}",
                octets[..3].join(":")
            )
        } else {
            format!("{group} \u{b7} {admin}")
        }
    };
    Some(Answer {
        text: colon,
        detail: format!("{kind} \u{b7} {hyphen} \u{b7} {dotted}"),
    })
}

/// `date <YYYY-MM-DD>`: the weekday and day-of-year, read
/// locally on the Gregorian calendar — a year is leap when
/// divisible by 4, except century years, which are leap only
/// when divisible by 400 (2000 was, 1900 was not). A second
/// date answers the signed day count between them, and a
/// `+30d` / `-7d` offset answers the landing date. Keyword
/// required; an impossible date (2026-02-29, 1900-02-29), a
/// loose spelling (2026-2-9) or a trailing token stays a
/// search. Years 0001-9999 only.
fn try_date(query: &str) -> Option<Answer> {
    fn leap(year: i64) -> bool {
        year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
    }
    fn parse(text: &str) -> Option<(i64, u32, u32)> {
        let b = text.as_bytes();
        if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
            return None;
        }
        let digits = |range: std::ops::Range<usize>| -> Option<i64> {
            let part = &text[range];
            if !part.bytes().all(|c| c.is_ascii_digit()) {
                return None;
            }
            part.parse().ok()
        };
        let year = digits(0..4)?;
        let month = digits(5..7)? as u32;
        let day = digits(8..10)? as u32;
        if year < 1 || !(1..=12).contains(&month) {
            return None;
        }
        let month_len = match month {
            2 if leap(year) => 29,
            2 => 28,
            4 | 6 | 9 | 11 => 30,
            _ => 31,
        };
        if day < 1 || day > month_len {
            return None;
        }
        Some((year, month, day))
    }
    // Days since 1970-01-01 (civil-from-days arithmetic; the
    // March-based year puts the leap day at the year's end).
    fn days((year, month, day): (i64, u32, u32)) -> i64 {
        let y = if month <= 2 { year - 1 } else { year };
        let era = if y >= 0 { y } else { y - 399 } / 400;
        let yoe = y - era * 400;
        let mp = if month > 2 { month - 3 } else { month + 9 } as i64;
        let doy = (153 * mp + 2) / 5 + day as i64 - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        era * 146_097 + doe - 719_468
    }
    fn civil(z: i64) -> Option<(i64, u32, u32)> {
        let z = z + 719_468;
        let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
        let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
        let year = yoe + era * 400 + if month <= 2 { 1 } else { 0 };
        if (1..=9999).contains(&year) {
            Some((year, month, day))
        } else {
            None
        }
    }
    fn weekday(day_count: i64) -> &'static str {
        // 1970-01-01 (day 0) was a Thursday.
        match (day_count + 4).rem_euclid(7) {
            0 => "Sunday",
            1 => "Monday",
            2 => "Tuesday",
            3 => "Wednesday",
            4 => "Thursday",
            5 => "Friday",
            _ => "Saturday",
        }
    }
    let tokens: Vec<&str> = query.split_whitespace().collect();
    let keyword = tokens.first()?;
    let is_weekday = keyword.eq_ignore_ascii_case("weekday");
    if !is_weekday && !keyword.eq_ignore_ascii_case("date") {
        return None;
    }
    let first = parse(tokens.get(1)?)?;
    let first_days = days(first);
    let detail = |extra: String| format!("{} \u{b7} {extra}", normalized(query));
    match tokens.len() {
        2 => {
            let year_len = if leap(first.0) { 366 } else { 365 };
            let day_of_year = first_days - days((first.0, 1, 1)) + 1;
            Some(Answer {
                text: weekday(first_days).to_string(),
                detail: detail(format!(
                    "day {day_of_year} of {year_len} \u{b7} Gregorian calendar"
                )),
            })
        }
        3 | 4 if !is_weekday => {
            let rest: Vec<&str> = tokens[2..]
                .iter()
                .copied()
                .filter(|t| !t.eq_ignore_ascii_case("to"))
                .collect();
            if rest.len() != 1 {
                return None;
            }
            let token = rest[0];
            if let Some(second) = parse(token) {
                let diff = days(second) - first_days;
                let unit = if diff.abs() == 1 { "day" } else { "days" };
                return Some(Answer {
                    text: format!("{diff} {unit}"),
                    detail: detail("second date minus first".to_string()),
                });
            }
            let (sign, amount) = match token.strip_prefix('+') {
                Some(a) => (1i64, a),
                None => (-1i64, token.strip_prefix('-')?),
            };
            let amount = amount
                .strip_suffix("days")
                .or_else(|| amount.strip_suffix("day"))
                .or_else(|| amount.strip_suffix('d'))
                .unwrap_or(amount);
            if amount.is_empty() || amount.len() > 7 || !amount.bytes().all(|c| c.is_ascii_digit())
            {
                return None;
            }
            let offset: i64 = amount.parse().ok()?;
            let landing = first_days + sign * offset;
            let (year, month, day) = civil(landing)?;
            Some(Answer {
                text: format!("{year:04}-{month:02}-{day:02}"),
                detail: detail(format!("{} \u{b7} Gregorian calendar", weekday(landing))),
            })
        }
        _ => None,
    }
}

/// `ip <address>`: which special-use block an IPv4 or IPv6
/// address sits in, read locally — private, loopback,
/// link-local, shared carrier-grade NAT space, documentation,
/// multicast, reserved, or no special block at all. The block
/// is matched by its prefix, not its first number: only
/// 172.16.0.0-172.31.255.255 is private, so 172.32.0.1 reads
/// as a public range. A public-range (or global-unicast)
/// answer says only that no special-use block matches;
/// whether the address is assigned or routed is not checked
/// and never claimed. Keyword required; one exact address,
/// brackets allowed around IPv6, a zone id stays a search.
fn try_ip(query: &str) -> Option<Answer> {
    use std::net::{Ipv4Addr, Ipv6Addr};
    let (keyword, rest) = query.split_once(char::is_whitespace)?;
    if !keyword.eq_ignore_ascii_case("ip") {
        return None;
    }
    let rest = rest.trim();
    if rest.is_empty() || rest.split_whitespace().count() != 1 {
        return None;
    }
    let bare = rest
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(rest);
    // (label, block, plain gloss); the first matching block wins,
    // so exact and narrow blocks are listed before wide ones.
    let (label, block, gloss): (&str, &str, &str) = if let Ok(v4) = bare.parse::<Ipv4Addr>() {
        let o = v4.octets();
        match o {
            [255, 255, 255, 255] => (
                "Limited broadcast",
                "255.255.255.255/32",
                "every host on the local link; routers never forward it",
            ),
            [0, 0, 0, 0] => (
                "Unspecified",
                "0.0.0.0/32",
                "this host on this network; not a real destination",
            ),
            [0, ..] => (
                "This network",
                "0.0.0.0/8",
                "source-only space; not a real destination",
            ),
            [10, ..] => (
                "Private",
                "10.0.0.0/8",
                "private-use; not routed on the public internet",
            ),
            [100, b, ..] if (64..=127).contains(&b) => (
                "Shared address space",
                "100.64.0.0/10",
                "carrier-grade NAT space between a provider and its customers",
            ),
            [127, ..] => (
                "Loopback",
                "127.0.0.0/8",
                "this machine itself; traffic never leaves it",
            ),
            [169, 254, ..] => (
                "Link-local",
                "169.254.0.0/16",
                "self-assigned when no DHCP answer arrives; never forwarded",
            ),
            [172, b, ..] if (16..=31).contains(&b) => (
                "Private",
                "172.16.0.0/12",
                "private-use; not routed on the public internet",
            ),
            [192, 0, 0, ..] => (
                "Protocol assignments",
                "192.0.0.0/24",
                "reserved for protocol use, not for a local network",
            ),
            [192, 0, 2, ..] | [198, 51, 100, ..] | [203, 0, 113, ..] => (
                "Documentation",
                "TEST-NET",
                "example addresses for documents; never a real host",
            ),
            [192, 168, ..] => (
                "Private",
                "192.168.0.0/16",
                "private-use; not routed on the public internet",
            ),
            [198, b, ..] if (18..=19).contains(&b) => (
                "Benchmarking",
                "198.18.0.0/15",
                "set aside for benchmark tests between separate subnets",
            ),
            [224..=239, ..] => (
                "Multicast",
                "224.0.0.0/4",
                "a group of receivers, never one host",
            ),
            [240..=255, ..] => (
                "Reserved",
                "240.0.0.0/4",
                "reserved for future use; most systems refuse it",
            ),
            _ => (
                "Public range",
                "no special-use block",
                "whether it is assigned or routed is not checked",
            ),
        }
    } else if let Ok(v6) = bare.parse::<Ipv6Addr>() {
        let seg = v6.segments();
        if v6.is_unspecified() {
            (
                "Unspecified",
                "::/128",
                "the absence of an address; not a real destination",
            )
        } else if v6.is_loopback() {
            (
                "Loopback",
                "::1/128",
                "this machine itself; traffic never leaves it",
            )
        } else if seg[..5] == [0, 0, 0, 0, 0] && seg[5] == 0xffff {
            (
                "IPv4-mapped",
                "::ffff:0:0/96",
                "an IPv4 address carried in IPv6 form",
            )
        } else if seg[0] == 0x0064 && seg[1] == 0xff9b && seg[2] == 0 {
            (
                "IPv4-IPv6 translation",
                "64:ff9b::/96",
                "translation space between the two protocols",
            )
        } else if (seg[0] == 0x2001 && seg[1] == 0x0db8) || (seg[0] == 0x3fff && seg[1] < 0x1000) {
            (
                "Documentation",
                "2001:db8::/32 and 3fff::/20",
                "example addresses for documents; never a real host",
            )
        } else if seg[0] & 0xfe00 == 0xfc00 {
            (
                "Unique-local",
                "fc00::/7",
                "private addressing inside one site; not routed globally",
            )
        } else if seg[0] & 0xffc0 == 0xfe80 {
            (
                "Link-local",
                "fe80::/10",
                "one link only; routers never forward it",
            )
        } else if seg[0] & 0xff00 == 0xff00 {
            (
                "Multicast",
                "ff00::/8",
                "a group of receivers, never one host",
            )
        } else if seg[0] & 0xe000 == 0x2000 {
            (
                "Global unicast range",
                "2000::/3",
                "whether it is assigned or routed is not checked",
            )
        } else {
            (
                "Reserved range",
                "outside 2000::/3",
                "not global unicast space; no ordinary host uses it",
            )
        }
    } else {
        return None;
    };
    Some(Answer {
        text: format!("{label} \u{2014} {block}"),
        detail: format!("{} \u{b7} {gloss}", normalized(query)),
    })
}

/// Absolute symbolic clauses (`u=rwx,go=rx`): every class
/// must be assigned exactly once, so the result is a whole
/// mode. Relative clauses (`u+x`) depend on the current
/// mode and stay searches, as do copy forms (`g=u`) and
/// the conditional `X`.
fn parse_chmod_clauses(mode: &str) -> Option<(u8, [u8; 3])> {
    let mut special = 0u8;
    let mut classes = [0u8; 3];
    let mut assigned = [false; 3];
    for clause in mode.split(',') {
        let (who, perms) = clause.split_once('=')?;
        if who.is_empty() || perms.contains('=') {
            return None;
        }
        let mut targets = [false; 3];
        let mut seen_who = [false; 4];
        for (i, c) in who.bytes().enumerate() {
            let slot = match c {
                b'u' => 0,
                b'g' => 1,
                b'o' => 2,
                b'a' => 3,
                _ => return None,
            };
            if seen_who[slot] || (slot == 3 && i > 0) || (slot != 3 && seen_who[3]) {
                return None;
            }
            seen_who[slot] = true;
            if slot == 3 {
                targets = [true; 3];
            } else {
                targets[slot] = true;
            }
        }
        let mut digit = 0u8;
        let mut seen_perm = [false; 5];
        for c in perms.bytes() {
            let (slot, bit) = match c {
                b'r' => (0, 4),
                b'w' => (1, 2),
                b'x' => (2, 1),
                b's' => (3, 0),
                b't' => (4, 0),
                _ => return None,
            };
            if seen_perm[slot] {
                return None;
            }
            seen_perm[slot] = true;
            digit |= bit;
        }
        if seen_perm[3] {
            match who {
                "u" => special |= 4,
                "g" => special |= 2,
                _ => return None,
            }
        }
        if seen_perm[4] {
            special |= 1;
        }
        for class in 0..3 {
            if targets[class] {
                if assigned[class] {
                    return None;
                }
                assigned[class] = true;
                classes[class] = digit;
            }
        }
    }
    if assigned.iter().all(|a| *a) {
        Some((special, classes))
    } else {
        None
    }
}

fn try_chmod(query: &str) -> Option<Answer> {
    let (keyword, rest) = query.split_once(char::is_whitespace)?;
    if !keyword.eq_ignore_ascii_case("chmod") {
        return None;
    }
    let mode = rest.trim();
    // Parse to (special, [owner, group, other]) digit triples.
    let (special, classes): (u8, [u8; 3]) = if (mode.len() == 3 || mode.len() == 4)
        && mode.bytes().all(|b| (b'0'..=b'7').contains(&b))
    {
        let d: Vec<u8> = mode.bytes().map(|b| b - b'0').collect();
        if d.len() == 4 {
            (d[0], [d[1], d[2], d[3]])
        } else {
            (0, [d[0], d[1], d[2]])
        }
    } else if mode.contains('=') {
        parse_chmod_clauses(mode)?
    } else {
        // Symbolic: nine positions, optionally behind one
        // file-type letter from an `ls -l` listing.
        let body = if mode.len() == 10
            && matches!(
                mode.as_bytes()[0],
                b'-' | b'd' | b'l' | b'b' | b'c' | b'p' | b's'
            ) {
            &mode[1..]
        } else {
            mode
        };
        if body.len() != 9 {
            return None;
        }
        let b = body.as_bytes();
        let mut special = 0u8;
        let mut classes = [0u8; 3];
        for class in 0..3 {
            let (r, w, x) = (b[class * 3], b[class * 3 + 1], b[class * 3 + 2]);
            if !matches!(r, b'r' | b'-') || !matches!(w, b'w' | b'-') {
                return None;
            }
            if r == b'r' {
                classes[class] |= 4;
            }
            if w == b'w' {
                classes[class] |= 2;
            }
            match (class, x) {
                (_, b'x') => classes[class] |= 1,
                (_, b'-') => {}
                (0, b's') => {
                    classes[class] |= 1;
                    special |= 4;
                }
                (0, b'S') => special |= 4,
                (1, b's') => {
                    classes[class] |= 1;
                    special |= 2;
                }
                (1, b'S') => special |= 2,
                (2, b't') => {
                    classes[class] |= 1;
                    special |= 1;
                }
                (2, b'T') => special |= 1,
                _ => return None,
            }
        }
        (special, classes)
    };
    let mut symbolic = String::new();
    for (class, digit) in classes.iter().enumerate() {
        symbolic.push(if digit & 4 != 0 { 'r' } else { '-' });
        symbolic.push(if digit & 2 != 0 { 'w' } else { '-' });
        symbolic.push(match (class, digit & 1 != 0) {
            (0, true) if special & 4 != 0 => 's',
            (0, false) if special & 4 != 0 => 'S',
            (1, true) if special & 2 != 0 => 's',
            (1, false) if special & 2 != 0 => 'S',
            (2, true) if special & 1 != 0 => 't',
            (2, false) if special & 1 != 0 => 'T',
            (_, true) => 'x',
            (_, false) => '-',
        });
    }
    let octal = if special != 0 {
        format!("{special}{}{}{}", classes[0], classes[1], classes[2])
    } else {
        format!("{}{}{}", classes[0], classes[1], classes[2])
    };
    let words = |digit: u8| {
        let mut parts = Vec::new();
        if digit & 4 != 0 {
            parts.push("read");
        }
        if digit & 2 != 0 {
            parts.push("write");
        }
        if digit & 1 != 0 {
            parts.push("execute");
        }
        if parts.is_empty() {
            "no access".to_string()
        } else {
            parts.join("/")
        }
    };
    let mut detail = format!(
        "chmod {octal} \u{b7} owner {} \u{b7} group {} \u{b7} others {}",
        words(classes[0]),
        words(classes[1]),
        words(classes[2])
    );
    let mut specials = Vec::new();
    if special & 4 != 0 {
        specials.push("setuid");
    }
    if special & 2 != 0 {
        specials.push("setgid");
    }
    if special & 1 != 0 {
        specials.push("sticky");
    }
    if !specials.is_empty() {
        detail.push_str(&format!(" \u{b7} {}", specials.join(" + ")));
    }
    // Answer in the other notation from the one typed.
    let typed_octal = mode.bytes().all(|b| b.is_ascii_digit());
    Some(Answer {
        text: if typed_octal { symbolic } else { octal },
        detail,
    })
}

/// `cron <schedule>`: read a five-field cron schedule
/// (minute hour day-of-month month day-of-week) in plain
/// words, locally, instead of pasting it into a website.
/// Lists, ranges, steps and month/weekday names are read;
/// 0 and 7 are both Sunday. When both day fields are
/// restricted, either one matching runs the job — the
/// classic cron trap — and the answer says so. The
/// `@hourly`/`@daily`/`@weekly`/`@monthly`/`@yearly`
/// aliases read too. Anything out of range, reversed, or
/// not exactly five fields stays a search.
fn try_cron(query: &str) -> Option<Answer> {
    let (keyword, rest) = query.split_once(char::is_whitespace)?;
    if !keyword.eq_ignore_ascii_case("cron") {
        return None;
    }
    let rest = rest.trim();
    let fields: Vec<&str> = match rest.to_ascii_lowercase().as_str() {
        "@hourly" => vec!["0", "*", "*", "*", "*"],
        "@daily" | "@midnight" => vec!["0", "0", "*", "*", "*"],
        "@weekly" => vec!["0", "0", "*", "*", "0"],
        "@monthly" => vec!["0", "0", "1", "*", "*"],
        "@yearly" | "@annually" => vec!["0", "0", "1", "1", "*"],
        _ => rest.split_whitespace().collect(),
    };
    if fields.len() != 5 {
        return None;
    }
    const MONTHS: [&str; 12] = [
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ];
    const DAYS: [&str; 8] = [
        "Sunday",
        "Monday",
        "Tuesday",
        "Wednesday",
        "Thursday",
        "Friday",
        "Saturday",
        "Sunday",
    ];
    // (low, high, names): names start at `low` when present.
    let specs: [(u32, u32, Option<&[&str]>); 5] = [
        (0, 59, None),
        (0, 23, None),
        (1, 31, None),
        (1, 12, Some(&MONTHS)),
        (0, 7, Some(&DAYS)),
    ];
    let mut desc: Vec<Option<String>> = Vec::new();
    let mut single: Vec<Option<u32>> = Vec::new();
    for (field, (low, high, names)) in fields.iter().zip(specs) {
        let (d, one) = cron_field(field, low, high, names)?;
        desc.push(d);
        single.push(one);
    }
    let time = match (single[0], single[1]) {
        (Some(m), Some(h)) => format!("at {h:02}:{m:02}"),
        _ if desc[0].is_none() && desc[1].is_none() => "every minute".to_string(),
        _ if desc[1].is_none() && desc[0].as_deref().is_some_and(|d| d.starts_with("every ")) => {
            format!("{} minutes", desc[0].as_deref().unwrap_or_default())
        }
        _ => format!(
            "minute {}, hour {}",
            desc[0].as_deref().unwrap_or("any"),
            desc[1].as_deref().unwrap_or("any")
        ),
    };
    // The DOM/DOW rule: OR only when BOTH fields are
    // restricted. A star-step field (`*/2`) still
    // carries cron's star flag, so it ANDs with the
    // other field — `0 0 */2 * 5` is Fridays that fall
    // on an odd day, not every odd day plus Fridays.
    let restricted = |field: &str| field != "*" && !field.starts_with("*/");
    let mut parts = vec![time];
    match (&desc[2], &desc[4]) {
        (Some(dom), Some(dow)) if restricted(fields[2]) && restricted(fields[4]) => parts.push(
            format!("on day {dom} of the month or on {dow} (either one matches)"),
        ),
        (Some(dom), Some(dow)) => parts.push(format!(
            "on day {dom} of the month and on {dow} (both must match)"
        )),
        (Some(dom), None) => parts.push(format!("on day {dom} of the month")),
        (None, Some(dow)) => parts.push(format!("on {dow}")),
        (None, None) => {
            if desc[3].is_some() || !parts[0].starts_with("every") {
                parts.push("every day".to_string());
            }
        }
    }
    if let Some(month) = &desc[3] {
        parts.push(format!("in {month}"));
    }
    let mut text = parts.join(", ");
    if let Some(first) = text.get_mut(..1) {
        first.make_ascii_uppercase();
    }
    Some(Answer {
        text,
        detail: "cron \u{b7} minute hour day month weekday".to_string(),
    })
}

/// One cron field: its plain-words form (`None` for `*`)
/// and its value when it is exactly one number.
fn cron_field(
    field: &str,
    low: u32,
    high: u32,
    names: Option<&[&str]>,
) -> Option<(Option<String>, Option<u32>)> {
    if field == "*" {
        return Some((None, None));
    }
    let value = |tok: &str| -> Option<u32> {
        if let Some(names) = names {
            if tok.len() == 3 && tok.chars().all(|c| c.is_ascii_alphabetic()) {
                let at = names
                    .iter()
                    .position(|n| n[..3].eq_ignore_ascii_case(tok))?;
                return Some(low + at as u32);
            }
        }
        if tok.is_empty() || !tok.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        let v: u32 = tok.parse().ok()?;
        (low..=high).contains(&v).then_some(v)
    };
    let label = |v: u32| -> String {
        match names {
            Some(names) => names[(v - low) as usize].to_string(),
            None => v.to_string(),
        }
    };
    let mut out: Vec<String> = Vec::new();
    let mut only: Option<u32> = None;
    for item in field.split(',') {
        if item.is_empty() {
            return None;
        }
        let (base, step) = match item.split_once('/') {
            Some((base, step)) => {
                let step: u32 = step.parse().ok()?;
                if step == 0 || step > high - low + 1 {
                    return None;
                }
                (base, Some(step))
            }
            None => (item, None),
        };
        if base == "*" {
            let step = step?;
            out.push(format!("every {step}"));
            only = None;
            continue;
        }
        if let Some((a, b)) = base.split_once('-') {
            let (a, b) = (value(a)?, value(b)?);
            if a > b {
                return None;
            }
            out.push(match step {
                Some(step) => format!("{}-{}/{}", label(a), label(b), step),
                None => format!("{}\u{2013}{}", label(a), label(b)),
            });
            only = None;
            continue;
        }
        if step.is_some() {
            return None;
        }
        let v = value(base)?;
        out.push(label(v));
        only = if out.len() == 1 { Some(v) } else { None };
    }
    Some((Some(out.join(", ")), only))
}

/// `uuid <value>`: read a UUID locally — its version and,
/// for the time-based versions (1, 6, 7), the moment
/// embedded in it — instead of pasting an identifier from
/// a log or database into a website. The keyword is
/// required, so a bare UUID stays a search/navigation.
/// The value must be exactly one UUID: the hyphenated
/// 8-4-4-4-12 form (optionally braced or `urn:uuid:`
/// prefixed) or 32 bare hex digits, either case. The
/// answer names the version and what fills the rest
/// (random, name-based, custom); a variant other than
/// the standard `10` bits is said plainly, because the
/// version digit then carries no standard meaning. The
/// nil and max values are named as the sentinels they
/// are. Times are UTC, never a guessed local zone, and
/// the detail row never echoes the value back.
fn try_uuid(query: &str) -> Option<Answer> {
    let (keyword, rest) = query.split_once(char::is_whitespace)?;
    if !keyword.eq_ignore_ascii_case("uuid") {
        return None;
    }
    let mut value = rest.trim();
    if value
        .get(..9)
        .is_some_and(|p| p.eq_ignore_ascii_case("urn:uuid:"))
    {
        value = &value[9..];
    }
    if value.len() >= 2 && value.starts_with('{') && value.ends_with('}') {
        value = &value[1..value.len() - 1];
    }
    // One token only, in one of the two exact shapes.
    if value.is_empty() || value.chars().any(char::is_whitespace) {
        return None;
    }
    let hex: String = if value.len() == 36 {
        let bytes = value.as_bytes();
        if [8, 13, 18, 23].iter().any(|&i| bytes[i] != b'-') {
            return None;
        }
        value.chars().filter(|c| *c != '-').collect()
    } else if value.len() == 32 {
        value.to_string()
    } else {
        return None;
    };
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let digit = |i: usize| (hex.as_bytes()[i] as char).to_digit(16).unwrap_or(0);
    let version = digit(12);
    let variant = digit(16);
    let detail = "uuid \u{b7} read locally".to_string();
    if hex.bytes().all(|b| b == b'0') {
        return Some(Answer {
            text: "nil UUID \u{b7} all zero bits".to_string(),
            detail,
        });
    }
    if hex.bytes().all(|b| b == b'f' || b == b'F') {
        return Some(Answer {
            text: "max UUID \u{b7} all one bits".to_string(),
            detail,
        });
    }
    // The standard layout is variant bits `10` (the 17th
    // digit is 8, 9, a or b); anything else is another
    // family, and its version digit means nothing here.
    if !(8..=11).contains(&variant) {
        let family = match variant {
            0..=7 => "reserved variant (0xx bits)",
            12..=13 => "reserved variant (110 bits)",
            _ => "reserved variant (111 bits)",
        };
        return Some(Answer {
            text: format!("UUID \u{b7} {family}, not the standard layout"),
            detail,
        });
    }
    // Gregorian 100-ns ticks since 1582-10-15, as versions
    // 1 and 6 carry them (6 stores the same count with the
    // fields reordered so values sort by time), read back
    // as Unix milliseconds. The offset between the epochs
    // is exact; sub-millisecond ticks are dropped, as the
    // row shows milliseconds.
    let gregorian_ms = |ticks: u128| -> i64 {
        const EPOCH_OFFSET_TICKS: u128 = 122_192_928_000_000_000;
        ((ticks as i128 - EPOCH_OFFSET_TICKS as i128) / 10_000) as i64
    };
    let field =
        |from: usize, to: usize| -> u128 { u128::from_str_radix(&hex[from..to], 16).unwrap_or(0) };
    let text = match version {
        1 => {
            // time_low, time_mid, time_hi (version nibble off).
            let ticks = ((field(13, 16) & 0x0fff) << 48) | (field(8, 12) << 32) | field(0, 8);
            format!(
                "version 1 \u{b7} time-based \u{b7} {}",
                format_utc_ms(gregorian_ms(ticks))
            )
        }
        6 => {
            // The same count, most significant field first.
            let ticks = (field(0, 12) << 12) | (field(13, 16) & 0x0fff);
            format!(
                "version 6 \u{b7} time-based, sortable \u{b7} {}",
                format_utc_ms(gregorian_ms(ticks))
            )
        }
        7 => {
            // First 48 bits: Unix milliseconds, big-endian.
            let ms = field(0, 12) as i64;
            format!(
                "version 7 \u{b7} time-based, sortable \u{b7} {}",
                format_utc_ms(ms)
            )
        }
        2 => "version 2 \u{b7} security (partial time)".to_string(),
        3 => "version 3 \u{b7} name-based (MD5)".to_string(),
        4 => "version 4 \u{b7} random".to_string(),
        5 => "version 5 \u{b7} name-based (SHA-1)".to_string(),
        8 => "version 8 \u{b7} custom".to_string(),
        _ => format!("version {version} \u{b7} not a defined version"),
    };
    Some(Answer { text, detail })
}

/// Unix milliseconds as `YYYY-MM-DD HH:MM:SS.mmm UTC`
/// (the same era arithmetic as the timestamp answer;
/// Euclidean division keeps pre-epoch dates exact, and
/// years past 9999 print in full).
fn format_utc_ms(ms: i64) -> String {
    let seconds = ms.div_euclid(1000);
    let ms_part = ms.rem_euclid(1000);
    let days = seconds.div_euclid(86_400);
    let day_seconds = seconds.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let mut year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    };
    if month <= 2 {
        year += 1;
    }
    let (hour, minute, second) = (
        day_seconds / 3600,
        (day_seconds % 3600) / 60,
        day_seconds % 60,
    );
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}.{ms_part:03} UTC")
}

/// `hex encode <text>` / `hex decode <hex>`: each UTF-8
/// byte as two lowercase hex digits, answered locally
/// instead of pasting the value into a website. Keyword
/// and verb are both required, so a bare hex token or a
/// search mentioning hex stays a search. Decoding needs
/// an even number of hex digits (either case, optional
/// `0x` prefix) forming plain text; odd length, stray
/// characters, and non-text bytes stay a search rather
/// than decoding partially into plausible bytes.
fn try_hex(query: &str) -> Option<Answer> {
    fn next_word(s: &str) -> Option<(&str, &str)> {
        let s = s.trim_start();
        let end = s.find(char::is_whitespace).unwrap_or(s.len());
        if end == 0 {
            return None;
        }
        Some((&s[..end], &s[end..]))
    }
    let (keyword, rest) = next_word(query)?;
    if !keyword.eq_ignore_ascii_case("hex") {
        return None;
    }
    let (verb, rest) = next_word(rest)?;
    let payload = rest.trim();
    if payload.is_empty() || payload.chars().any(char::is_control) {
        return None;
    }
    let text = if verb.eq_ignore_ascii_case("encode") {
        let mut out = String::with_capacity(payload.len() * 2);
        for &b in payload.as_bytes() {
            out.push(char::from(b"0123456789abcdef"[usize::from(b >> 4)]));
            out.push(char::from(b"0123456789abcdef"[usize::from(b & 0x0f)]));
        }
        out
    } else if verb.eq_ignore_ascii_case("decode") {
        let digits = payload
            .strip_prefix("0x")
            .or_else(|| payload.strip_prefix("0X"))
            .unwrap_or(payload);
        if digits.is_empty() || digits.len() % 2 != 0 {
            return None;
        }
        let hex = |b: u8| -> Option<u8> {
            match b {
                b'0'..=b'9' => Some(b - b'0'),
                b'a'..=b'f' => Some(b - b'a' + 10),
                b'A'..=b'F' => Some(b - b'A' + 10),
                _ => None,
            }
        };
        let bytes = digits.as_bytes();
        let mut out = Vec::with_capacity(bytes.len() / 2);
        for pair in bytes.as_chunks::<2>().0 {
            out.push((hex(pair[0])? << 4) | hex(pair[1])?);
        }
        let text = String::from_utf8(out).ok()?;
        if text.is_empty() || text.chars().any(char::is_control) {
            return None;
        }
        text
    } else {
        return None;
    };
    Some(Answer {
        text,
        detail: normalized(query),
    })
}

/// `html escape <text>` / `html decode <text>`: markup
/// escaping answered locally instead of pasting the text
/// into a converter website. Keyword and verb are both
/// required. Escaping covers the five characters with a
/// syntactic role in HTML text or a quoted attribute value
/// (`&` first by construction, then `<`, `>`, `"` and `'`
/// as `&#39;` — the numeric form every parser reads,
/// where the named `&apos;` is HTML5-only); everything
/// else, accents and emoji included, stays literal UTF-8.
/// Decoding reads decimal and hexadecimal numeric
/// references plus a short list of common named ones, each
/// closed by its semicolon; an unknown name, a missing
/// semicolon, a null/surrogate/out-of-range number, or a
/// C1 number (128-159, which HTML silently remaps to a
/// legacy encoding's characters) stays a search instead of
/// guessing. Plain text with nothing to decode also stays
/// a search. This is HTML escaping only: it does not make
/// a value safe inside a script, a URL or an unquoted
/// attribute, and the detail row says so.
fn try_html(query: &str) -> Option<Answer> {
    fn next_word(s: &str) -> Option<(&str, &str)> {
        let s = s.trim_start();
        let end = s.find(char::is_whitespace).unwrap_or(s.len());
        if end == 0 {
            return None;
        }
        Some((&s[..end], &s[end..]))
    }
    let (keyword, rest) = next_word(query)?;
    if !keyword.eq_ignore_ascii_case("html") {
        return None;
    }
    let (verb, rest) = next_word(rest)?;
    let payload = rest.trim();
    if payload.is_empty() || payload.chars().any(char::is_control) {
        return None;
    }
    let (text, detail) = if verb.eq_ignore_ascii_case("escape") {
        let mut out = String::with_capacity(payload.len());
        let mut escaped = 0usize;
        for c in payload.chars() {
            match c {
                '&' => out.push_str("&amp;"),
                '<' => out.push_str("&lt;"),
                '>' => out.push_str("&gt;"),
                '"' => out.push_str("&quot;"),
                '\'' => out.push_str("&#39;"),
                _ => {
                    out.push(c);
                    continue;
                }
            }
            escaped += 1;
        }
        let detail = if escaped == 0 {
            "Nothing needed escaping — safe as HTML text or in a quoted attribute".to_string()
        } else {
            format!(
                "{escaped} character{} escaped — for HTML text or a quoted attribute, not a script or URL",
                if escaped == 1 { "" } else { "s" }
            )
        };
        (out, detail)
    } else if verb.eq_ignore_ascii_case("decode") {
        const NAMED: &[(&str, char)] = &[
            ("amp", '&'),
            ("lt", '<'),
            ("gt", '>'),
            ("quot", '"'),
            ("apos", '\''),
            ("nbsp", '\u{a0}'),
            ("copy", '\u{a9}'),
            ("reg", '\u{ae}'),
            ("trade", '\u{2122}'),
            ("euro", '\u{20ac}'),
            ("pound", '\u{a3}'),
            ("yen", '\u{a5}'),
            ("cent", '\u{a2}'),
            ("deg", '\u{b0}'),
            ("plusmn", '\u{b1}'),
            ("times", '\u{d7}'),
            ("divide", '\u{f7}'),
            ("mdash", '\u{2014}'),
            ("ndash", '\u{2013}'),
            ("hellip", '\u{2026}'),
            ("ldquo", '\u{201c}'),
            ("rdquo", '\u{201d}'),
            ("lsquo", '\u{2018}'),
            ("rsquo", '\u{2019}'),
            ("laquo", '\u{ab}'),
            ("raquo", '\u{bb}'),
            ("sect", '\u{a7}'),
            ("para", '\u{b6}'),
            ("middot", '\u{b7}'),
            ("bull", '\u{2022}'),
            ("larr", '\u{2190}'),
            ("rarr", '\u{2192}'),
            ("eacute", '\u{e9}'),
            ("ccedil", '\u{e7}'),
            ("szlig", '\u{df}'),
            ("agrave", '\u{e0}'),
            ("uuml", '\u{fc}'),
            ("ouml", '\u{f6}'),
            ("auml", '\u{e4}'),
            ("ntilde", '\u{f1}'),
        ];
        let mut out = String::with_capacity(payload.len());
        let mut decoded = 0usize;
        let mut rest = payload;
        while let Some(at) = rest.find('&') {
            out.push_str(&rest[..at]);
            let tail = &rest[at + 1..];
            let end = tail.find(';')?;
            let body = &tail[..end];
            let c = if let Some(num) = body.strip_prefix('#') {
                let value =
                    if let Some(hex) = num.strip_prefix('x').or_else(|| num.strip_prefix('X')) {
                        if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                            return None;
                        }
                        u32::from_str_radix(hex, 16).ok()?
                    } else {
                        if num.is_empty() || !num.bytes().all(|b| b.is_ascii_digit()) {
                            return None;
                        }
                        num.parse::<u32>().ok()?
                    };
                // Null, C1 remaps and controls are not plain
                // text; surrogates and past-maximum fail here.
                if value == 0 || (0x80..=0x9f).contains(&value) {
                    return None;
                }
                let c = char::from_u32(value)?;
                if c.is_control() {
                    return None;
                }
                c
            } else {
                NAMED
                    .iter()
                    .find(|(name, _)| *name == body)
                    .map(|(_, c)| *c)?
            };
            out.push(c);
            decoded += 1;
            rest = &tail[end + 1..];
        }
        out.push_str(rest);
        if decoded == 0 || out.is_empty() {
            return None;
        }
        let detail = format!(
            "{decoded} reference{} decoded",
            if decoded == 1 { "" } else { "s" }
        );
        (out, detail)
    } else {
        return None;
    };
    Some(Answer { text, detail })
}

/// `slug <title>`: a URL slug for a page or post title,
/// answered locally instead of pasting the title into a
/// generator website. Keyword required. The slug is
/// lowercase `[a-z0-9]` words joined by single hyphens,
/// never leading or trailing: accents fold to their base
/// letter (precomposed or combining), `ß`/`æ`/`œ`/`þ`
/// expand, apostrophes vanish inside a word, `&` reads as
/// "and", and every other run of characters is one
/// separator. Letters outside that folding (other
/// scripts) cannot be guessed, so they are dropped and
/// the detail row says how many — never silently. A
/// title with nothing slug-able stays a search.
fn try_slug(query: &str) -> Option<Answer> {
    let (keyword, rest) = query.split_once(char::is_whitespace)?;
    if !keyword.eq_ignore_ascii_case("slug") {
        return None;
    }
    let title = rest.trim();
    if title.is_empty() || title.chars().any(char::is_control) {
        return None;
    }
    fn folded(c: char) -> Option<&'static str> {
        Some(match c {
            'à'..='å' | 'ā' | 'ă' | 'ą' => "a",
            'ç' | 'ć' | 'č' => "c",
            'ď' | 'đ' | 'ð' => "d",
            'è'..='ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' => "e",
            'ì'..='ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' | 'ı' => "i",
            'ł' => "l",
            'ñ' | 'ń' | 'ň' => "n",
            'ò'..='ö' | 'ø' | 'ō' | 'ŏ' | 'ő' => "o",
            'ŕ' | 'ř' => "r",
            'ś' | 'ş' | 'š' => "s",
            'ť' | 'ţ' => "t",
            'ù'..='ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' => "u",
            'ý' | 'ÿ' => "y",
            'ź' | 'ż' | 'ž' => "z",
            'ß' => "ss",
            'æ' => "ae",
            'œ' => "oe",
            'þ' => "th",
            _ => return None,
        })
    }
    let mut slug = String::with_capacity(title.len());
    let mut dropped = 0usize;
    let mut separator = false;
    for c in title.chars() {
        if ('\u{300}'..='\u{36f}').contains(&c) || c == '\'' || c == '\u{2019}' {
            continue;
        }
        let piece: &str = if c == '&' {
            "and"
        } else if c.is_ascii_alphanumeric() {
            // One ASCII char, lowered in place below.
            if separator && !slug.is_empty() {
                slug.push('-');
            }
            separator = false;
            slug.push(c.to_ascii_lowercase());
            continue;
        } else if let Some(f) = folded(c.to_lowercase().next().unwrap_or(c)) {
            f
        } else {
            if c.is_alphabetic() {
                dropped += 1;
            }
            separator = true;
            continue;
        };
        if (separator || c == '&') && !slug.is_empty() {
            slug.push('-');
        }
        separator = c == '&';
        slug.push_str(piece);
    }
    if slug.is_empty() {
        return None;
    }
    let words = slug.matches('-').count() + 1;
    let mut detail = if title == slug {
        "Already a slug".to_string()
    } else {
        format!(
            "{words} word{} · {} characters",
            if words == 1 { "" } else { "s" },
            slug.len()
        )
    };
    if dropped > 0 {
        detail.push_str(&format!(
            " — {dropped} letter{} outside Latin folding dropped, check the result",
            if dropped == 1 { "" } else { "s" }
        ));
    }
    Some(Answer { text: slug, detail })
}

/// `exit 137`: what a shell/CI exit status means, read
/// locally. 0 is success; 126/127 mean the command could
/// not start; 129-159 are 128 + a signal number (137 =
/// SIGKILL, often out of memory; 139 = SIGSEGV, a crash;
/// 143 = SIGTERM, asked to stop); the negative form some
/// tools print (`exit -9`) and a signal name (`exit
/// SIGKILL`) read the same way. Small codes are the
/// program's own choice and carry no universal meaning,
/// and the row says so instead of guessing. A program can
/// also exit with a signal-shaped number itself, so the
/// detail keeps that caveat. Leading zeroes (octal-shaped),
/// codes past 255 and trailing tokens stay searches.
fn try_exit(query: &str) -> Option<Answer> {
    let (keyword, rest) = query.split_once(char::is_whitespace)?;
    if !keyword.eq_ignore_ascii_case("exit") {
        return None;
    }
    let token = rest.trim();
    if token.is_empty() || token.contains(char::is_whitespace) {
        return None;
    }
    const SIGNALS: [&str; 31] = [
        "SIGHUP",
        "SIGINT",
        "SIGQUIT",
        "SIGILL",
        "SIGTRAP",
        "SIGABRT",
        "SIGBUS",
        "SIGFPE",
        "SIGKILL",
        "SIGUSR1",
        "SIGSEGV",
        "SIGUSR2",
        "SIGPIPE",
        "SIGALRM",
        "SIGTERM",
        "SIGSTKFLT",
        "SIGCHLD",
        "SIGCONT",
        "SIGSTOP",
        "SIGTSTP",
        "SIGTTIN",
        "SIGTTOU",
        "SIGURG",
        "SIGXCPU",
        "SIGXFSZ",
        "SIGVTALRM",
        "SIGPROF",
        "SIGWINCH",
        "SIGIO",
        "SIGPWR",
        "SIGSYS",
    ];
    fn gloss(signal: &str) -> &'static str {
        match signal {
            "SIGHUP" => "terminal closed or controlling process ended",
            "SIGINT" => "interrupted, usually Ctrl+C",
            "SIGQUIT" => "quit from the terminal, with a core dump",
            "SIGILL" => "illegal CPU instruction",
            "SIGABRT" => "the program aborted itself, often a failed check",
            "SIGBUS" => "bus error, a bad memory access",
            "SIGFPE" => "arithmetic fault, such as dividing by zero",
            "SIGKILL" => "killed outright, cannot be caught; often out of memory",
            "SIGSEGV" => "segmentation fault, touched memory it did not own",
            "SIGPIPE" => "wrote to a pipe whose reader had closed",
            "SIGALRM" => "its alarm timer fired",
            "SIGTERM" => "asked to stop, the polite termination request",
            "SIGSTOP" => "stopped, cannot be caught",
            "SIGXCPU" => "CPU time limit reached",
            "SIGXFSZ" => "file size limit reached",
            _ => "ended by this signal",
        }
    }
    let signal_answer = |n: usize| -> Answer {
        let name = SIGNALS[n - 1];
        Answer {
            text: format!("{} (signal {n})", name),
            detail: format!(
                "exit {} = 128 + {n} — {}; a program can also choose this number itself, so check its log",
                128 + n,
                gloss(name)
            ),
        }
    };
    let upper = token.to_ascii_uppercase();
    let bare = upper.strip_prefix("SIG").unwrap_or(&upper);
    if let Some(pos) = SIGNALS.iter().position(|name| &name[3..] == bare) {
        return Some(signal_answer(pos + 1));
    }
    let (negative, digits) = match token.strip_prefix('-') {
        Some(d) => (true, d),
        None => (false, token),
    };
    if digits.is_empty()
        || !digits.bytes().all(|b| b.is_ascii_digit())
        || (digits.len() > 1 && digits.starts_with('0'))
    {
        return None;
    }
    let value: u32 = digits.parse().ok()?;
    if negative {
        return (1..=31)
            .contains(&value)
            .then(|| signal_answer(value as usize));
    }
    let (text, detail) = match value {
        0 => (
            "Success".to_string(),
            "exit 0 — the program finished normally".to_string(),
        ),
        1 => (
            "General error".to_string(),
            "exit 1 — the program reported a failure; its own log says which".to_string(),
        ),
        2 => (
            "Misuse".to_string(),
            "exit 2 — often bad arguments or shell misuse; the program's usage text says which"
                .to_string(),
        ),
        126 => (
            "Cannot execute".to_string(),
            "exit 126 — the command exists but could not run: not executable, a directory, or a noexec mount"
                .to_string(),
        ),
        127 => (
            "Command not found".to_string(),
            "exit 127 — the shell found no such command: check PATH, spelling, and the shebang line"
                .to_string(),
        ),
        128 => (
            "Invalid exit argument".to_string(),
            "exit 128 — often exit called with a value outside 0-255".to_string(),
        ),
        129..=159 => return Some(signal_answer((value - 128) as usize)),
        255 => (
            "Overloaded failure".to_string(),
            "exit 255 — a generic failure for many programs, and a connection error for some remote wrappers; check the log"
                .to_string(),
        ),
        3..=125 | 160..=254 => (
            format!("Program's own code {value}"),
            format!(
                "exit {value} — chosen by the program itself, no universal meaning; its documentation or log defines it"
            ),
        ),
        _ => return None,
    };
    Some(Answer { text, detail })
}

/// `csp script-src` / `csp unsafe-inline` / `csp 'self'`:
/// what one content-security-policy directive or source
/// keyword does, read locally. The traps that bite are
/// named: `default-src` is only a fallback for fetch
/// directives, so `base-uri`, `form-action` and
/// `frame-ancestors` must be set themselves;
/// `'unsafe-inline'` next to a nonce or hash is ignored,
/// and on its own it lets injected inline code run;
/// `'unsafe-eval'` re-enables string-to-code calls for
/// the whole page; a nonce must be fresh per response or
/// it is just a learnable password. The keyword is
/// required, one token only, and a pasted nonce or hash
/// value is read by its prefix and never echoed back.
fn try_csp(query: &str) -> Option<Answer> {
    let (keyword, rest) = query.split_once(char::is_whitespace)?;
    if !keyword.eq_ignore_ascii_case("csp") {
        return None;
    }
    let token = rest.trim();
    if token.is_empty() || token.contains(char::is_whitespace) {
        return None;
    }
    let bare = token
        .strip_prefix('\'')
        .and_then(|t| t.strip_suffix('\''))
        .unwrap_or(token)
        .to_ascii_lowercase();
    // A nonce or hash source is read by its prefix only;
    // the value itself is never echoed back.
    if let Some(kind) = ["nonce", "sha256", "sha384", "sha512"]
        .iter()
        .find(|k| bare.starts_with(&format!("{k}-")) && bare.len() > k.len() + 1)
    {
        let (head, detail) = if *kind == "nonce" {
            (
                "'nonce-\u{2026}' \u{2014} one inline block carrying this nonce",
                "a random value generated fresh for every response, repeated in the tag's nonce attribute; only matching inline scripts or styles run, and a reused nonce is a value an attacker can learn and copy",
            )
        } else {
            (
                "a hash source \u{2014} one exact inline block",
                "the base64 digest of the block's exact text, whitespace included; any edit changes the digest and the block stops running, so hashes suit static builds",
            )
        };
        return Some(Answer {
            text: head.to_string(),
            detail: format!("csp {kind}-\u{2026} \u{2014} {detail}"),
        });
    }
    // (name, headline, what it does + the trap)
    const WORDS: [(&str, &str, &str); 21] = [
        ("default-src", "the fallback for fetch directives", "any fetch directive not set falls back to this list; it does not cover base-uri, form-action or frame-ancestors, which must be set themselves"),
        ("script-src", "where JavaScript may load and run from", "the most security-critical directive: inline code and eval are blocked unless a source here allows them; prefer a fresh nonce or a hash over 'unsafe-inline'"),
        ("style-src", "where stylesheets and inline styles may come from", "inline style elements and style attributes are blocked unless a nonce, hash or 'unsafe-inline' allows them; moving CSS into files avoids the keyword"),
        ("img-src", "where images and favicons may load from", "data: and blob: images need naming here explicitly; a blocked image logs the directive that refused it"),
        ("connect-src", "where fetch, XHR, WebSocket and EventSource may connect", "this limits where requests may go; whether a cross-origin response can be read is a separate check on the other server"),
        ("font-src", "where web fonts may load from", "a font served from another host needs that host named here, and data: fonts need data: named"),
        ("media-src", "where audio and video may load from", "blob: media, which players often build in memory, needs blob: named here"),
        ("object-src", "where object and embed plugins may load from", "set it to 'none' unless the page truly embeds plugin content; it closes an old script-injection path"),
        ("frame-src", "what this page may embed in frames", "controls the frames this page opens; who may frame this page is frame-ancestors, the other direction"),
        ("worker-src", "where worker and service worker scripts may load from", "falls back through child-src and script-src when unset; a service worker also needs a same-origin script"),
        ("base-uri", "URLs allowed in the base element", "not covered by default-src: without it, an injected base element can send every relative link to another host; 'none' or 'self' closes it"),
        ("form-action", "where forms on this page may submit", "not covered by default-src; naming 'self' stops an injected form posting what was typed to another host"),
        ("frame-ancestors", "who may embed this page in a frame", "the clickjacking defence, replacing the older framing header; 'none' blocks all framing, and it is ignored when delivered in a meta element"),
        ("sandbox", "applies an iframe-style sandbox to the page itself", "with no tokens it blocks scripts, forms and same-origin access at once; each token hands one ability back"),
        ("self", "the page's own origin", "scheme, host and port must all match the document; subdomains are not included"),
        ("none", "nothing at all", "blocks everything for that directive; combining it with other sources makes it ignored, so it stands alone"),
        ("unsafe-inline", "allow inline scripts and styles", "it cannot tell your inline code from injected code, so it undoes most of the protection; next to a nonce or hash it is ignored entirely"),
        ("unsafe-eval", "allow eval and other string-to-code calls", "re-enables eval(), Function() and string timers for the whole page; replace the library that needs it, or isolate that page"),
        ("strict-dynamic", "scripts loaded by a trusted script are trusted", "a script allowed by nonce or hash may load further scripts without a host list; host sources beside it are ignored by browsers that understand it"),
        ("unsafe-hashes", "allow listed inline event handlers by hash", "lets specific onclick-style handlers run when their exact text is hashed in the policy, without allowing all inline code"),
        ("report-only", "log violations, block nothing", "the report-only header runs the policy as a trial: violations are reported, the page still works; enforce only after the reports are clean"),
    ];
    let found = WORDS.iter().find(|w| w.0 == bare)?;
    let shown = if matches!(found.0, "self" | "none")
        || (found.0.contains('-')
            && !found.0.ends_with("-src")
            && !matches!(
                found.0,
                "base-uri" | "form-action" | "frame-ancestors" | "report-only"
            )) {
        format!("'{}'", found.0)
    } else {
        found.0.to_string()
    };
    Some(Answer {
        text: format!("{} \u{2014} {}", shown, found.1),
        detail: format!("csp {} \u{2014} {}", shown, found.2),
    })
}

/// `cache no-cache` / `cache max-age=3600`: what a
/// Cache-Control directive does, read locally. The two
/// that bite are named plainly: `no-cache` still allows
/// storage (it forces a check before reuse; `no-store`
/// is the one that forbids keeping a copy), and
/// `max-age` counts from when the origin generated the
/// response, not from when it arrived. A seconds value
/// is read back in plain units. One directive only: a
/// whole header value, an unknown name, a value on a
/// directive that takes none, and a negative or
/// non-integer seconds count stay searches.
fn try_cache(query: &str) -> Option<Answer> {
    let (keyword, rest) = query.split_once(char::is_whitespace)?;
    if !keyword.eq_ignore_ascii_case("cache") {
        return None;
    }
    let token = rest.trim();
    if token.is_empty() || token.contains(char::is_whitespace) || token.contains(',') {
        return None;
    }
    let (name, value) = match token.split_once('=') {
        Some((n, v)) => (n.to_ascii_lowercase(), Some(v)),
        None => (token.to_ascii_lowercase(), None),
    };
    // (name, takes seconds, headline, what it does + the trap)
    const WORDS: [(&str, bool, &str, &str); 16] = [
        ("max-age", true, "seconds a response stays fresh", "freshness counts from when the origin generated the response, not from when it arrived, so time in a shared cache (the Age header) is already spent; max-age=0 means check before any reuse"),
        ("s-maxage", true, "seconds fresh in shared caches only", "the browser's own cache ignores it; in a shared cache it overrides max-age and Expires, and once stale the shared cache must check before reuse"),
        ("no-cache", false, "may store, but check before every reuse", "despite the name it allows storage: the stored copy must be validated with the origin before each reuse; to forbid keeping a copy at all, the directive is no-store"),
        ("no-store", false, "do not store this at all", "no cache, private or shared, may keep any part of the request or response; use it for sensitive pages and one-time tokens"),
        ("private", false, "only the visitor's own browser may store it", "shared caches must not store it; the directive for per-user pages, and for responses carrying a per-response nonce a shared copy would hand to everyone"),
        ("public", false, "shared caches may store it", "unlocks shared storage even for a response to an authorized request; on an ordinary cacheable response it adds nothing"),
        ("must-revalidate", false, "once stale, check before any reuse", "while fresh the copy is reused as usual; once stale it must be validated, and if the origin cannot be reached the cache answers an error instead of serving stale"),
        ("proxy-revalidate", false, "must-revalidate for shared caches only", "the browser's own cache is not bound by it; shared caches must check once the copy is stale"),
        ("immutable", false, "will not change while fresh", "skips the check a reload would otherwise send; it belongs on hashed, versioned file names with a long max-age, never on a file that changes under the same name"),
        ("stale-while-revalidate", true, "seconds a stale copy may serve while refreshing", "after freshness ends, the stale copy may be served for this long while a fresh one is fetched in the background"),
        ("stale-if-error", true, "seconds a stale copy may serve on origin error", "if the origin answers 500, 502, 503 or 504, the stale copy may be served for this long instead of the error"),
        ("no-transform", false, "intermediaries must not alter the content", "stops proxies converting or recompressing the response, for example shrinking images on the way through"),
        ("only-if-cached", false, "answer from cache or not at all (request)", "a request directive: a cache that has no suitable stored copy answers an error instead of contacting the origin"),
        ("max-stale", true, "seconds past freshness a copy is still accepted (request)", "a request directive: the client accepts a response that went stale up to this long ago"),
        ("min-fresh", true, "seconds of freshness still required (request)", "a request directive: the stored copy must stay fresh for at least this much longer"),
        ("must-understand", false, "store only if the status code's caching is understood", "pair it with no-store as the fallback: a cache that does not understand it ignores it, and no-store then keeps the response out"),
    ];
    let found = WORDS.iter().find(|w| w.0 == name)?;
    match value {
        None => Some(Answer {
            text: if found.1 {
                format!("{}=N \u{2014} {}", found.0, found.2)
            } else {
                format!("{} \u{2014} {}", found.0, found.2)
            },
            detail: format!("cache {} \u{2014} {}", found.0, found.3),
        }),
        Some(v) => {
            if !found.1 || v.is_empty() || !v.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            if v.len() > 1 && v.starts_with('0') {
                return None;
            }
            let secs: u64 = v.parse().ok()?;
            if secs > 999_999_999 {
                return None;
            }
            Some(Answer {
                text: format!("{}={} \u{2014} {}", found.0, secs, plain_seconds(secs)),
                detail: format!("cache {}={} \u{2014} {}", found.0, secs, found.3),
            })
        }
    }
}

/// `cookie SameSite=Strict` / `cookie HttpOnly`: what a
/// Set-Cookie attribute does, read locally. The traps
/// are named plainly: `SameSite=None` and `Partitioned`
/// are rejected without `Secure`, `Path` is not a
/// security boundary, omitting `Domain` is the tighter
/// host-only form, and `Max-Age` beats `Expires` (zero
/// or negative deletes). One attribute only; an unknown
/// name, a value on a flag, and a whole header stay
/// searches. No cookie value is ever read or echoed.
fn try_cookie(query: &str) -> Option<Answer> {
    let (keyword, rest) = query.split_once(char::is_whitespace)?;
    if !keyword.eq_ignore_ascii_case("cookie") {
        return None;
    }
    let token = rest.trim();
    if token.is_empty() || token.contains(char::is_whitespace) || token.contains(';') {
        return None;
    }
    let (name, value) = match token.split_once('=') {
        Some((n, v)) => (n.to_ascii_lowercase(), Some(v)),
        None => (token.to_ascii_lowercase(), None),
    };
    // SameSite values read bare too: `cookie strict`.
    let (name, value) = if value.is_none() && matches!(name.as_str(), "strict" | "lax" | "none") {
        (
            "samesite".to_string(),
            Some(match name.as_str() {
                "strict" => "Strict",
                "lax" => "Lax",
                _ => "None",
            }),
        )
    } else {
        (name, value)
    };
    let answer = |shown: &str, headline: &str, detail: &str| Answer {
        text: format!("{shown} \u{2014} {headline}"),
        detail: format!("cookie {shown} \u{2014} {detail}"),
    };
    match (name.as_str(), value) {
        ("secure", None) => Some(answer("Secure", "sent only over HTTPS", "localhost is the exception; an insecure page cannot set it, and it does not hide the value from script \u{2014} that is HttpOnly")),
        ("httponly", None) => Some(answer("HttpOnly", "script cannot read it", "hidden from document.cookie, so injected script cannot steal the value; it still rides requests script makes")),
        ("partitioned", None) => Some(answer("Partitioned", "stored separately per top-level site", "an embed keeps its own state on each site instead of one cross-site identity; Secure must be set too, or the cookie is rejected")),
        ("samesite", None) => Some(answer("SameSite", "whether it rides cross-site requests", "Strict: same site only; Lax: plus cross-site top-level navigation with a safe method; None: everywhere, and Secure is required")),
        ("samesite", Some(v)) if v.eq_ignore_ascii_case("strict") => Some(answer("SameSite=Strict", "same site only", "not sent on a cross-site link click either, so the first request after arriving from another site can look signed out")),
        ("samesite", Some(v)) if v.eq_ignore_ascii_case("lax") => Some(answer("SameSite=Lax", "same site, plus top-level link clicks", "cross-site top-level navigation with a safe method carries it; cross-site form posts, frames and fetch do not")),
        ("samesite", Some(v)) if v.eq_ignore_ascii_case("none") => Some(answer("SameSite=None", "sent same-site and cross-site", "Secure must be set too, or the cookie is rejected; reserve it for embeds that truly need cross-site state")),
        ("domain", None) => Some(answer("Domain", "which hosts receive it", "setting it shares the cookie with every subdomain; omitting it is tighter \u{2014} host-only, returned only to the exact host that set it")),
        ("domain", Some(v)) if !v.is_empty() => Some(answer("Domain", "which hosts receive it", "setting it shares the cookie with every subdomain; omitting it is tighter \u{2014} host-only, returned only to the exact host that set it")),
        ("path", None) => Some(answer("Path", "which URL paths receive it", "Path=/docs matches /docs and below, not /docsets; it is not a security boundary and does not hide the cookie from other paths")),
        ("path", Some(v)) if v.starts_with('/') => Some(answer("Path", "which URL paths receive it", "Path=/docs matches /docs and below, not /docsets; it is not a security boundary and does not hide the cookie from other paths")),
        ("expires", None) => Some(answer("Expires", "the date it dies", "without Expires or Max-Age it is a session cookie, removed when the browser shuts down (session restore can bring it back); Max-Age wins when both are set")),
        ("max-age", None) => Some(answer("Max-Age=N", "seconds until it dies", "counts from when the cookie is set and beats Expires when both are present; zero or negative deletes the cookie at once")),
        ("max-age", Some(v)) => {
            let secs: i64 = v.parse().ok()?;
            if !(-999_999_999..=999_999_999).contains(&secs)
                || v != secs.to_string()
            {
                return None;
            }
            if secs <= 0 {
                Some(answer(&format!("Max-Age={secs}"), "deletes the cookie at once", "zero or negative expires it immediately; Max-Age beats Expires when both are set"))
            } else {
                Some(answer(&format!("Max-Age={secs}"), &plain_seconds(secs as u64), "counts from when the cookie is set and beats Expires when both are present"))
            }
        }
        ("__secure-", None) => Some(answer("__Secure-", "name prefix demanding Secure", "a cookie with this name is accepted only with Secure, set from a secure page")),
        ("__host-", None) => Some(answer("__Host-", "name prefix binding it to one host", "accepted only with Secure, no Domain, and Path=/ \u{2014} one host only, and no subdomain or path can override it")),
        ("__http-", None) => Some(answer("__Http-", "name prefix demanding Secure and HttpOnly", "proves the cookie came from a Set-Cookie header, never from script; support is newer, so do not rely on it alone")),
        ("__host-http-", None) => Some(answer("__Host-Http-", "host-bound and header-only", "Secure and HttpOnly, no Domain, Path=/ \u{2014} the __Host- rules plus proof it came from a header, never from script")),
        _ => None,
    }
}

/// `method PUT` reads an HTTP request method: what it
/// does, and whether it is safe (read-only), idempotent
/// (repeating it lands the same state) and cacheable.
/// The nine standard methods plus QUERY; a custom verb
/// stays a search, its meaning is the server's to define.
fn try_method(query: &str) -> Option<Answer> {
    let (keyword, rest) = query.split_once(char::is_whitespace)?;
    if !keyword.eq_ignore_ascii_case("method") {
        return None;
    }
    let token = rest.trim();
    if token.is_empty() || token.contains(char::is_whitespace) {
        return None;
    }
    let (shown, headline, detail) = match token.to_ascii_uppercase().as_str() {
        "GET" => ("GET", "read a resource", "safe, idempotent and cacheable; should carry no request body, and a crawler or prefetcher may follow it unasked"),
        "HEAD" => ("HEAD", "GET without the body", "safe, idempotent and cacheable; same headers as GET, so it checks size or freshness without downloading"),
        "QUERY" => ("QUERY", "read with a request body", "safe, idempotent and cacheable like GET, but the query rides in the body with defined meaning; support is newer, so check the server accepts it"),
        "POST" => ("POST", "submit, often creating or changing state", "not safe and not idempotent \u{2014} repeating it can create twice, so a retry needs care; cacheable only with explicit freshness and a matching Content-Location"),
        "PUT" => ("PUT", "replace the whole resource", "not safe, but idempotent \u{2014} sending the same body twice lands the same state, so retries are sound; not cacheable"),
        "PATCH" => ("PATCH", "apply a partial change", "not safe and not idempotent in general \u{2014} whether a repeat is harmless depends on the patch format; cacheable only with explicit freshness and a matching Content-Location"),
        "DELETE" => ("DELETE", "remove the resource", "not safe, but idempotent \u{2014} the second call finds it already gone and the state is the same; not cacheable"),
        "OPTIONS" => ("OPTIONS", "ask what the resource allows", "safe and idempotent, not cacheable; a cross-origin preflight uses it before the real request"),
        "TRACE" => ("TRACE", "loop the request back for debugging", "safe and idempotent, not cacheable; servers commonly disable it, since it can echo headers back"),
        "CONNECT" => ("CONNECT", "open a tunnel through a proxy", "not safe, not idempotent, not cacheable; after it succeeds the connection carries raw bytes, usually TLS"),
        _ => return None,
    };
    Some(Answer {
        text: format!("{shown} \u{2014} {headline}"),
        detail: format!("method {shown} \u{2014} {detail}"),
    })
}

/// `cors allow-origin` / `cors preflight`: a CORS header
/// or step read locally. The traps that bite are named:
/// a wildcard origin never works with credentials, one
/// header holds one origin (several are echoed from an
/// allowlist with `Vary: Origin`), `*` in allow-headers
/// never covers Authorization, and a preflight carries
/// no credentials so it must be answered before auth.
/// A pasted origin value is never echoed back.
fn try_cors(query: &str) -> Option<Answer> {
    let (keyword, rest) = query.split_once(char::is_whitespace)?;
    if !keyword.eq_ignore_ascii_case("cors") {
        return None;
    }
    let token = rest.trim();
    if token.is_empty() || token.contains(char::is_whitespace) {
        return None;
    }
    let lower = token.to_ascii_lowercase();
    let name = lower.strip_prefix("access-control-").unwrap_or(&lower);
    // max-age=<seconds> reads its value in plain units.
    if let Some(value) = name.strip_prefix("max-age=") {
        if value.is_empty()
            || (value.len() > 1 && value.starts_with('0'))
            || !value.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let secs: u64 = value.parse().ok()?;
        if secs > 31_536_000 {
            return None;
        }
        return Some(Answer {
            text: format!("Access-Control-Max-Age \u{2014} {}", plain_seconds(secs)),
            detail: "cors max-age \u{2014} how long a preflight answer may be cached; browsers cap it well below a week, so a larger value buys nothing".to_string(),
        });
    }
    if name.contains('=') {
        // allow-origin=* is the one value worth reading;
        // any other pasted value stays a search, unechoed.
        if name == "allow-origin=*" {
            return Some(Answer {
                text: "Access-Control-Allow-Origin: * \u{2014} any origin may read".to_string(),
                detail: "cors allow-origin \u{2014} fine for a public, cookie-free response; with credentials the browser refuses it, so echo the one exact origin instead".to_string(),
            });
        }
        return None;
    }
    let (shown, headline, detail) = match name {
        "allow-origin" | "origin" => ("Access-Control-Allow-Origin", "which one origin may read the response", "one origin or * only, never a list \u{2014} for several, echo the matching request Origin from an allowlist and send Vary: Origin; * never works with credentials, and the literal null should not be allowed"),
        "allow-credentials" | "credentials" => ("Access-Control-Allow-Credentials", "cookies and HTTP auth may ride and be read", "only the value true counts; it demands an exact echoed origin, since every wildcard is refused or read literally on a credentialed request"),
        "allow-methods" | "methods" => ("Access-Control-Allow-Methods", "methods the preflight permits", "list every method beyond GET, HEAD and POST the real request uses, or the browser never sends it"),
        "allow-headers" | "headers" => ("Access-Control-Allow-Headers", "request headers the preflight permits", "list every non-safelisted header by name \u{2014} * never covers Authorization, which must always be named explicitly"),
        "expose-headers" | "expose" => ("Access-Control-Expose-Headers", "response headers script may read", "without it script sees only the safelisted few, so a header like ETag reads as missing even though it was sent"),
        "max-age" => ("Access-Control-Max-Age", "how long a preflight answer may be cached", "seconds, on the preflight answer only; browsers cap it well below a week, so a larger value buys nothing"),
        "request-method" => ("Access-Control-Request-Method", "the real method, named by the preflight", "sent by the browser on the OPTIONS preflight, which carries no credentials \u{2014} answer it before any auth check"),
        "request-headers" => ("Access-Control-Request-Headers", "the non-safelisted headers, named by the preflight", "sent by the browser on the OPTIONS preflight; every name here must be covered by the answer's allow-headers"),
        "preflight" => ("preflight", "the browser asks first with OPTIONS", "needed when the method, a header, or the content type is not safelisted; it carries no credentials, needs an ok status plus allow headers, and the real response still needs its own allow-origin"),
        _ => return None,
    };
    Some(Answer {
        text: format!("{shown} \u{2014} {headline}"),
        detail: format!("cors {name} \u{2014} {detail}"),
    })
}

/// `referrer strict-origin-when-cross-origin`: what a
/// Referrer-Policy value puts in the Referer header,
/// read locally. The answer is the three cases side
/// by side (same origin / cross origin at the same
/// security level / HTTPS to HTTP downgrade), since
/// that is where the eight values differ. A token
/// outside the eight stays a search; in a real page
/// an unrecognized token is ignored and the browser
/// default applies, which the detail row names.
fn try_referrer(query: &str) -> Option<Answer> {
    let (keyword, rest) = query.split_once(char::is_whitespace)?;
    if !keyword.eq_ignore_ascii_case("referrer") && !keyword.eq_ignore_ascii_case("referrer-policy")
    {
        return None;
    }
    let token = rest.trim();
    if token.is_empty() || token.contains(char::is_whitespace) {
        return None;
    }
    let name = token.to_ascii_lowercase();
    let (same, cross, down, note) = match name.as_str() {
        "no-referrer" => ("nothing", "nothing", "nothing", "the tightest value; referral analytics see no origin at all, so outbound partners cannot credit the visit"),
        "same-origin" => ("full URL", "nothing", "nothing", "full address stays internal and other origins learn nothing, not even the origin"),
        "strict-origin" => ("origin only", "origin only", "nothing", "only the origin ever leaves, even same-origin; path and query stay home"),
        "strict-origin-when-cross-origin" => ("full URL", "origin only", "nothing", "the browser default when no policy is set or the value is not recognized; full address internal, bare origin across, nothing on a downgrade"),
        "origin" => ("origin only", "origin only", "origin only", "like strict-origin but the origin still goes to a plain-HTTP destination"),
        "origin-when-cross-origin" => ("full URL", "origin only", "origin only", "like the default but the origin still goes to a plain-HTTP destination"),
        "no-referrer-when-downgrade" => ("full URL", "full URL", "nothing", "the old browser default; it leaks path and query to every other origin at the same security level and only guards the downgrade hop"),
        "unsafe-url" => ("full URL", "full URL", "full URL", "never a good value: path and query, tokens included, go to every destination, plain HTTP included; a stray referrerpolicy attribute can also override the header per element"),
        _ => return None,
    };
    Some(Answer {
        text: format!("{name} \u{2014} same origin: {same} \u{b7} cross origin: {cross} \u{b7} HTTPS to HTTP: {down}"),
        detail: format!("referrer {name} \u{2014} {note}; the fragment never rides in Referer under any value"),
    })
}

/// `hsts max-age=31536000` / `hsts preload`: one
/// Strict-Transport-Security directive read locally.
/// The header counts only when it arrives over trusted
/// HTTPS (ignored over plain HTTP, in a meta element,
/// and for a bare IP), the first visit is uncovered
/// until a policy is learned or preloaded, certificate
/// errors on a covered host cannot be clicked past,
/// and `max-age=0` deletes the learned policy.
/// `preload` is not in the RFC: it asks for the
/// built-in list, needs a year plus includeSubDomains,
/// and removal takes months. One directive only; a
/// whole header stays a search.
fn try_hsts(query: &str) -> Option<Answer> {
    let (keyword, rest) = query.split_once(char::is_whitespace)?;
    if !keyword.eq_ignore_ascii_case("hsts")
        && !keyword.eq_ignore_ascii_case("strict-transport-security")
    {
        return None;
    }
    let token = rest.trim();
    if token.is_empty() || token.contains(char::is_whitespace) || token.contains(';') {
        return None;
    }
    let (name, value) = match token.split_once('=') {
        Some((n, v)) => (n.to_ascii_lowercase(), Some(v)),
        None => (token.to_ascii_lowercase(), None),
    };
    match name.as_str() {
        "max-age" => match value {
            None => Some(Answer {
                text: "max-age=N \u{2014} seconds the browser forces HTTPS for this host".into(),
                detail: "hsts max-age \u{2014} required, counted from when the header arrived over trusted HTTPS; every later header restarts the countdown, and the first visit before any policy is learned still goes out plain".into(),
            }),
            Some(v) => {
                if v.is_empty() || !v.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                if v.len() > 1 && v.starts_with('0') {
                    return None;
                }
                let secs: u64 = v.parse().ok()?;
                if secs > 999_999_999 {
                    return None;
                }
                let note = if secs == 0 {
                    "sent over trusted HTTPS this deletes the learned policy for this host; it does not erase a parent policy or a preload entry, and browsers that never return keep the old rule until it expires"
                } else if secs < 604_800 {
                    "a short value like this is the safe first step: raise it in stages (minutes, a week, a month) and wait each stage out before going longer"
                } else if secs >= 31_536_000 {
                    "a year or more; while it runs a lapsed certificate locks visitors out with no click-past, so renewal must never slip"
                } else {
                    "counted from receipt over trusted HTTPS; a shorter replacement reaches only visitors who return and receive it"
                };
                Some(Answer {
                    text: format!("max-age={secs} \u{2014} {}", plain_seconds(secs)),
                    detail: format!("hsts max-age={secs} \u{2014} {note}"),
                })
            }
        },
        "includesubdomains" | "include-subdomains" if value.is_none() => Some(Answer {
            text: "includeSubDomains \u{2014} the HTTPS-only rule covers every subdomain".into(),
            detail: "hsts includeSubDomains \u{2014} every subdomain, nested and internal ones included, must work over HTTPS from that moment; the names you forgot are the ones that break, so inventory them first".into(),
        }),
        "preload" if value.is_none() => Some(Answer {
            text: "preload \u{2014} asks for the browsers' built-in HTTPS-only list".into(),
            detail: "hsts preload \u{2014} not part of the RFC; listing needs max-age of at least a year (31536000), includeSubDomains, a valid certificate and every subdomain on HTTPS, it closes the first-visit gap, and removal takes months, so treat it as close to permanent and add it last".into(),
        }),
        _ => None,
    }
}

/// Permissions-Policy feature read locally: which
/// origins may use a powerful browser feature on this
/// page and in its frames. `()` switches it off
/// everywhere including the page itself, `(self)` is
/// the page's own origin, `*` is every origin — but
/// consent prompts still apply and a cross-origin
/// frame also needs the feature in its `allow`
/// attribute. An unlisted feature keeps its own
/// default allowlist (`self` or `*`, per feature), so
/// leaving one out is not the same as switching it
/// off. The old Feature-Policy spelling
/// (`camera 'none'`) is a different syntax; a pasted
/// origin allowlist stays a search and is not echoed.
fn try_permissions(query: &str) -> Option<Answer> {
    let (keyword, rest) = query.split_once(char::is_whitespace)?;
    if !keyword.eq_ignore_ascii_case("permissions")
        && !keyword.eq_ignore_ascii_case("permissions-policy")
    {
        return None;
    }
    let token = rest.trim();
    if token.is_empty() || token.contains(char::is_whitespace) || token.contains(',') {
        return None;
    }
    let (name, value) = match token.split_once('=') {
        Some((n, v)) => (n.to_ascii_lowercase(), Some(v)),
        None => (token.to_ascii_lowercase(), None),
    };
    let controls = match name.as_str() {
        "camera" => "video capture",
        "microphone" => "audio capture",
        "geolocation" => "the device's location",
        "display-capture" => "screen sharing",
        "fullscreen" => "fullscreen mode",
        "payment" => "the Payment Request sheet",
        "autoplay" => "media autoplay",
        "encrypted-media" => "encrypted media playback",
        "picture-in-picture" => "picture-in-picture video",
        "usb" => "USB devices",
        "serial" => "serial ports",
        "hid" => "human-interface devices",
        "bluetooth" => "Bluetooth devices",
        "midi" => "MIDI devices",
        "clipboard-read" => "reading the clipboard",
        "clipboard-write" => "writing the clipboard",
        "screen-wake-lock" => "keeping the screen awake",
        "web-share" => "the share sheet",
        "accelerometer" | "gyroscope" | "magnetometer" => "motion and orientation sensors",
        "sync-xhr" => "synchronous XMLHttpRequest",
        "unload" => "unload event handlers (non-standard; handlers keep a page out of the back/forward cache)",
        _ => return None,
    };
    let (text, note) = match value {
        None => (
            format!("{name} \u{2014} controls {controls}"),
            "unlisted in the header it keeps its own default allowlist (self or *, per feature); write =() to switch it off, =(self) for your own origin only".to_string(),
        ),
        Some("()") => (
            format!("{name}=() \u{2014} off for every origin, this page included"),
            "the browser never prompts for a feature the policy already denied; use =(self) if your own pages still need it".to_string(),
        ),
        Some("(self)") => (
            format!("{name}=(self) \u{2014} your own origin only"),
            "same-origin frames inherit it; a cross-origin frame is denied unless its origin is listed too and the frame carries the feature in its allow attribute".to_string(),
        ),
        Some("*") => (
            format!("{name}=* \u{2014} every origin may use it"),
            "the wildcard skips neither consent (camera and location still prompt) nor the iframe allow attribute a cross-origin frame needs; prefer =(self) unless embeds truly need it".to_string(),
        ),
        Some(_) => return None,
    };
    Some(Answer {
        text,
        detail: format!("permissions {name} \u{2014} controls {controls}; {note}"),
    })
}

/// `coop same-origin` / `coep require-corp` /
/// `corp same-site`: one cross-origin isolation header
/// value read locally. COOP severs the window.opener
/// link, COEP makes cross-origin subresources opt in,
/// CORP says who may embed this resource. COOP
/// same-origin plus a COEP value is what turns on
/// cross-origin isolation (crossOriginIsolated), the
/// gate for SharedArrayBuffer and precise timers;
/// either header alone does not. One value only; a
/// whole header or a report-only form stays a search.
fn try_cross_origin(query: &str) -> Option<Answer> {
    let (keyword, rest) = query.split_once(char::is_whitespace)?;
    let header = match keyword.to_ascii_lowercase().as_str() {
        "coop" | "cross-origin-opener-policy" => "coop",
        "coep" | "cross-origin-embedder-policy" => "coep",
        "corp" | "cross-origin-resource-policy" => "corp",
        _ => return None,
    };
    let token = rest.trim();
    if token.is_empty() || token.contains(char::is_whitespace) || token.contains(';') {
        return None;
    }
    let name = token.to_ascii_lowercase();
    let (text, note) = match (header, name.as_str()) {
        ("coop", "unsafe-none") => ("unsafe-none \u{2014} the default: opener windows keep their link to this page", "a cross-origin opener can still reach window.opener and swap this tab later (tabnabbing); any stricter value cuts that link"),
        ("coop", "same-origin-allow-popups") => ("same-origin-allow-popups \u{2014} isolated from openers, popups you open keep their link", "the value for pages that need OAuth or payment popups to talk back; it does not count toward cross-origin isolation"),
        ("coop", "same-origin") => ("same-origin \u{2014} only same-origin windows share a browsing context group", "cross-origin openers and popups lose window.opener both ways, so popup callbacks break; with a COEP value this is half of cross-origin isolation"),
        ("coop", "noopener-allow-popups") => ("noopener-allow-popups \u{2014} opener link cut, popups you open keep theirs", "newer value: like same-origin-allow-popups but same-origin openers are cut too; support is thinner, so check before relying on it"),
        ("coep", "unsafe-none") => ("unsafe-none \u{2014} the default: cross-origin subresources load freely", "no opt-in is asked of images, scripts or frames from other origins, and the page cannot be cross-origin isolated"),
        ("coep", "require-corp") => ("require-corp \u{2014} every cross-origin subresource must opt in", "each one needs a CORP header or a CORS response or it is blocked, which breaks third-party embeds until they opt in; with COOP same-origin this turns on cross-origin isolation"),
        ("coep", "credentialless") => ("credentialless \u{2014} cross-origin subresources load without credentials", "no cookies ride along and no CORP opt-in is needed, so embeds keep working logged-out; with COOP same-origin this also turns on cross-origin isolation"),
        ("corp", "same-origin") => ("same-origin \u{2014} only this origin may embed the resource", "the tightest value; a public asset or CDN file meant to be hot-linked will break under it, so use cross-origin there"),
        ("corp", "same-site") => ("same-site \u{2014} this site and its subdomains may embed the resource", "the usual baseline for site assets: sibling subdomains keep working, other sites cannot pull the file into their process"),
        ("corp", "cross-origin") => ("cross-origin \u{2014} any origin may embed the resource", "for genuinely public files; it is also the opt-in a require-corp page needs from your resource"),
        _ => return None,
    };
    Some(Answer {
        text: text.into(),
        detail: format!("{header} {name} \u{2014} {note}"),
    })
}

/// `isbn 0-306-40615-2` / `isbn 978-0-306-40615-7`: one
/// ISBN checked and read in its other form, locally.
/// ISBN-10 weights run 10 down to 2 against mod 11 (a
/// check value of 10 is written X, last position only);
/// ISBN-13 is the EAN-13 rule, weights 1 and 3 against
/// mod 10, and only the 978/979 prefixes are ISBNs.
/// Converting drops the old check digit and computes a
/// fresh one — the two checksums are unrelated, so the
/// last digit usually changes — and a 979 number has no
/// ISBN-10 form at all. A valid check digit proves the
/// number is well formed, never that it was assigned.
fn try_isbn(query: &str) -> Option<Answer> {
    let (keyword, rest) = query.split_once(char::is_whitespace)?;
    if !keyword.eq_ignore_ascii_case("isbn") {
        return None;
    }
    let compact: String = rest
        .chars()
        .filter(|c| *c != '-' && !c.is_whitespace())
        .collect();
    let check10 = |body: &[u8]| -> u8 {
        let sum: u32 = body
            .iter()
            .enumerate()
            .map(|(i, d)| u32::from(d - b'0') * (10 - i as u32))
            .sum();
        ((11 - sum % 11) % 11) as u8
    };
    let check13 = |body: &[u8]| -> u8 {
        let sum: u32 = body
            .iter()
            .enumerate()
            .map(|(i, d)| u32::from(d - b'0') * if i % 2 == 0 { 1 } else { 3 })
            .sum();
        ((10 - sum % 10) % 10) as u8
    };
    let bytes = compact.as_bytes();
    match bytes.len() {
        10 => {
            if !bytes[..9].iter().all(u8::is_ascii_digit) {
                return None;
            }
            let given = match bytes[9] {
                b'0'..=b'9' => bytes[9] - b'0',
                b'X' | b'x' => 10,
                _ => return None,
            };
            let expected = check10(&bytes[..9]);
            let shown = |v: u8| {
                if v == 10 {
                    "X".to_string()
                } else {
                    v.to_string()
                }
            };
            if given != expected {
                return Some(Answer {
                    text: format!(
                        "check digit wrong \u{2014} expected {}, not {}",
                        shown(expected),
                        shown(given)
                    ),
                    detail: format!(
                        "isbn {compact} \u{2014} ISBN-10 check digit is mod 11 over weights 10 to 2; one wrong digit or a swapped pair shows here, but which digit is wrong cannot be told from the check alone"
                    ),
                });
            }
            let body13 = format!("978{}", &compact[..9]);
            let isbn13 = format!("{body13}{}", check13(body13.as_bytes()));
            Some(Answer {
                text: isbn13.clone(),
                detail: format!(
                    "isbn {compact} \u{2014} ISBN-10 check digit valid; ISBN-13 form {isbn13} (978 in front, fresh check digit, the old one dropped); a valid check digit proves well-formed, not that the number was assigned"
                ),
            })
        }
        13 => {
            if !bytes.iter().all(u8::is_ascii_digit)
                || !(compact.starts_with("978") || compact.starts_with("979"))
            {
                return None;
            }
            let given = bytes[12] - b'0';
            let expected = check13(&bytes[..12]);
            if given != expected {
                return Some(Answer {
                    text: format!("check digit wrong \u{2014} expected {expected}, not {given}"),
                    detail: format!(
                        "isbn {compact} \u{2014} ISBN-13 check digit is the EAN-13 rule, weights 1 and 3 against mod 10; it catches every single wrong digit, but a swapped pair differing by 5 slips past"
                    ),
                });
            }
            if compact.starts_with("979") {
                return Some(Answer {
                    text: compact.clone(),
                    detail: format!(
                        "isbn {compact} \u{2014} ISBN-13 check digit valid; a 979 number has no ISBN-10 form, so record it in full; a valid check digit proves well-formed, not that the number was assigned"
                    ),
                });
            }
            let body10 = &compact[3..12];
            let check = check10(body10.as_bytes());
            let isbn10 = format!(
                "{body10}{}",
                if check == 10 {
                    "X".to_string()
                } else {
                    check.to_string()
                }
            );
            Some(Answer {
                text: isbn10.clone(),
                detail: format!(
                    "isbn {compact} \u{2014} ISBN-13 check digit valid; ISBN-10 form {isbn10} (978 dropped, fresh mod-11 check digit); a valid check digit proves well-formed, not that the number was assigned"
                ),
            })
        }
        _ => None,
    }
}

/// `frame deny` / `frame sameorigin` / `frame allow-from`:
/// one X-Frame-Options value read locally. DENY blocks
/// every frame, embed and object, same origin included;
/// SAMEORIGIN needs every ancestor frame on the page's
/// own origin; ALLOW-FROM is obsolete — modern browsers
/// ignore the whole header, so a page relying on it is
/// frameable by anyone unless CSP frame-ancestors says
/// otherwise. The header works only as a real response
/// header (a meta element has no effect), and a pasted
/// origin after ALLOW-FROM is never echoed back.
fn try_frame(query: &str) -> Option<Answer> {
    let mut parts = query.split_whitespace();
    let keyword = parts.next()?;
    if !keyword.eq_ignore_ascii_case("frame") && !keyword.eq_ignore_ascii_case("x-frame-options") {
        return None;
    }
    let value = parts.next()?.to_ascii_lowercase();
    let extra = parts.next();
    if parts.next().is_some() {
        return None;
    }
    let (text, detail) = match (value.as_str(), extra) {
        ("deny", None) => (
            "DENY \u{2014} no framing at all",
            "x-frame-options DENY \u{2014} the document cannot load in any frame, iframe, embed or object, its own origin included; the clickjacking guard; CSP frame-ancestors 'none' is the modern form and wins when both are sent; a meta element has no effect, the real response header only",
        ),
        ("sameorigin", None) => (
            "SAMEORIGIN \u{2014} own origin only",
            "x-frame-options SAMEORIGIN \u{2014} framing only when every ancestor frame shares the page's origin (scheme, host and port together, so a subdomain is a different origin); CSP frame-ancestors 'self' is the modern form and wins when both are sent; a meta element has no effect, the real response header only",
        ),
        ("allow-from", origin) => {
            if let Some(origin) = origin {
                let lower = origin.to_ascii_lowercase();
                if !lower.starts_with("http://") && !lower.starts_with("https://") {
                    return None;
                }
            }
            (
                "ALLOW-FROM \u{2014} obsolete, ignored",
                "x-frame-options ALLOW-FROM \u{2014} obsolete: modern browsers ignore the whole header, so the page is frameable by anyone unless CSP frame-ancestors restricts it; name the trusted origins there instead; the pasted origin is not echoed back",
            )
        }
        _ => return None,
    };
    Some(Answer {
        text: text.into(),
        detail: detail.into(),
    })
}

/// `iban GB82 WEST 1234 5698 7654 32`: one IBAN checked
/// locally, so a bank number never has to be pasted into a
/// validator website. Spaces and hyphens are cosmetic; the
/// country length (for the countries in the short list)
/// and the mod-97 check digits are verified. The account
/// number itself is never echoed back — the row names only
/// the country, the length and the check digits — and a
/// pass proves the string is well-formed, never that the
/// account exists or is open.
fn try_iban(query: &str) -> Option<Answer> {
    let (keyword, rest) = query.split_once(char::is_whitespace)?;
    if !keyword.eq_ignore_ascii_case("iban") {
        return None;
    }
    let compact: String = rest
        .chars()
        .filter(|c| *c != '-' && !c.is_whitespace())
        .map(|c| c.to_ascii_uppercase())
        .collect();
    let bytes = compact.as_bytes();
    if !(15..=34).contains(&bytes.len())
        || !bytes[..2].iter().all(u8::is_ascii_alphabetic)
        || !bytes[2..4].iter().all(u8::is_ascii_digit)
        || !bytes[4..].iter().all(u8::is_ascii_alphanumeric)
    {
        return None;
    }
    let country = &compact[..2];
    let expected_len = match country {
        "AL" | "HU" | "PL" => 28,
        "AT" | "LU" => 20,
        "BE" => 16,
        "CH" => 21,
        "CY" => 28,
        "CZ" => 24,
        "DE" | "GB" | "IE" => 22,
        "DK" | "FI" | "NL" => 18,
        "ES" | "SA" | "SE" => 24,
        "FR" | "GR" | "IT" => 27,
        "HR" => 21,
        "MT" => 31,
        "NO" => 15,
        "PT" => 25,
        _ => return None,
    };
    if bytes.len() != expected_len {
        return Some(Answer {
            text: format!(
                "length wrong \u{2014} {country} IBANs are {expected_len} characters, not {}",
                bytes.len()
            ),
            detail: format!(
                "iban {country} \u{2014} each country fixes one total length (country code, two check digits, then the domestic account part); a missing or extra character shows here before the checksum is even read; the number itself is not echoed back"
            ),
        });
    }
    // Mod 97 over the rearranged value, digit by digit: the
    // expanded number is far longer than any integer type.
    let mod97 = |check: &str| -> u32 {
        let mut rem = 0_u32;
        for c in compact[4..]
            .chars()
            .chain(country.chars())
            .chain(check.chars())
        {
            match c.to_digit(10) {
                Some(d) => rem = (rem * 10 + d) % 97,
                None => {
                    let v = c as u32 - 'A' as u32 + 10;
                    rem = (rem * 100 + v) % 97;
                }
            }
        }
        rem
    };
    let given = &compact[2..4];
    if mod97(given) != 1 {
        let expected = 98 - mod97("00");
        return Some(Answer {
            text: format!("check digits wrong \u{2014} expected {expected:02}, not {given}"),
            detail: format!(
                "iban {country} \u{2014} the two check digits make the whole value leave remainder 1 under mod 97 (letters read A=10 to Z=35); a mistyped or swapped character shows here, but which one cannot be told from the check alone; the number itself is not echoed back"
            ),
        });
    }
    Some(Answer {
        text: format!("valid IBAN \u{2014} {country}, {expected_len} characters"),
        detail: format!(
            "iban {country} \u{2014} length and check digits {given} pass (mod 97 leaves remainder 1); that proves the string is well-formed, not that the account exists or is open; the number itself is not echoed back"
        ),
    })
}

/// `sri sha384-<base64>`: one integrity value checked
/// locally, so a hash copied from a page can be read
/// without a validator website. Only sha256, sha384 and
/// sha512 are integrity algorithms; a weaker name is
/// ignored by the browser, which leaves the resource
/// unpinned. The digest length and padding are exact for
/// each algorithm, several tokens read by the strongest-
/// wins / same-algorithm-any-match rule, and the digest
/// itself is never echoed back.
fn try_sri(query: &str) -> Option<Answer> {
    let mut parts = query.split_whitespace();
    let keyword = parts.next()?;
    if !keyword.eq_ignore_ascii_case("sri") && !keyword.eq_ignore_ascii_case("integrity") {
        return None;
    }
    let tokens: Vec<&str> = parts.collect();
    if tokens.is_empty() || tokens.len() > 4 {
        return None;
    }
    // (name, digest bytes, base64 chars, trailing `=` count)
    let shape = |algo: &str| match algo {
        "sha256" => Some((32_usize, 44_usize, 1_usize)),
        "sha384" => Some((48, 64, 0)),
        "sha512" => Some((64, 88, 2)),
        _ => None,
    };
    let mut valid: Vec<(&str, usize)> = Vec::new();
    let mut weak: Vec<String> = Vec::new();
    for token in &tokens {
        let (algo, digest) = token.split_once('-')?;
        let algo = algo.to_ascii_lowercase();
        if matches!(algo.as_str(), "md5" | "sha1" | "sha224") {
            if digest.is_empty()
                || !digest
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/' || b == b'=')
            {
                return None;
            }
            weak.push(algo);
            continue;
        }
        let (bytes, chars, pads) = shape(&algo)?;
        if digest.is_empty()
            || !digest
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/' || b == b'=')
        {
            return None;
        }
        if digest.len() != chars {
            return Some(Answer {
                text: format!(
                    "digest length wrong \u{2014} {algo} is {chars} base64 characters, not {}",
                    digest.len()
                ),
                detail: format!(
                    "sri {algo} \u{2014} the digest is the base64 of the raw response bytes ({bytes} bytes here), so one fixed length; a shorter or longer value never matches and the resource is refused; the digest itself is not echoed back"
                ),
            });
        }
        let body = &digest[..chars - pads];
        if !body
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/')
            || !digest[chars - pads..].bytes().all(|b| b == b'=')
        {
            return Some(Answer {
                text: format!("digest padding wrong \u{2014} {algo} ends with {pads} `=`"),
                detail: format!(
                    "sri {algo} \u{2014} standard base64 of {bytes} bytes ends with exactly {pads} pad character(s) and `=` appears nowhere else; a value padded any other way never matches and the resource is refused; the digest itself is not echoed back"
                ),
            });
        }
        // Leak-free name: keep the static spelling.
        let name = match algo.as_str() {
            "sha256" => "sha256",
            "sha384" => "sha384",
            _ => "sha512",
        };
        valid.push((name, bytes));
    }
    if valid.is_empty() {
        let algo = weak.first()?;
        return Some(Answer {
            text: format!("{algo} \u{2014} not an integrity algorithm"),
            detail: format!(
                "sri {algo} \u{2014} only sha256, sha384 and sha512 pin a resource; an unrecognized token is ignored, so this value alone leaves the script or stylesheet unpinned and any changed bytes still run; use sha384 unless there is a reason not to"
            ),
        });
    }
    let strongest = valid.iter().max_by_key(|(_, bytes)| *bytes).copied()?;
    let deciding = valid.iter().filter(|(_, b)| *b == strongest.1).count();
    let weak_note = if weak.is_empty() {
        String::new()
    } else {
        format!("; the {} token is ignored", weak.join(", "))
    };
    let (text, rule) = if tokens.len() == 1 {
        (
            format!("valid {} integrity \u{2014} {}-byte digest", strongest.0, strongest.1),
            "the browser hashes the fetched bytes and refuses the resource as a network error when they differ by even one byte".to_string(),
        )
    } else if deciding > 1 {
        (
            format!("{} integrity tokens \u{2014} any {} match passes", tokens.len(), strongest.0),
            "several tokens of the strongest algorithm present pass when any one matches, which is how a rollover between two file versions is allowed".to_string(),
        )
    } else {
        (
            format!("{} integrity tokens \u{2014} {} decides", tokens.len(), strongest.0),
            "with different algorithms present only the strongest is checked, so a weaker token beside it neither helps nor weakens the pin".to_string(),
        )
    };
    Some(Answer {
        text,
        detail: format!(
            "sri {} \u{2014} {rule}{weak_note}; a cross-origin resource also needs crossorigin plus an Access-Control-Allow-Origin that permits your origin, or it always fails to load; the pin covers scripts, stylesheets and preloads, not images or frames, so pin a versioned URL and update hash and URL together; the digest itself is not echoed back",
            strongest.0
        ),
    })
}

/// `etag W/"0815"` / `etag "abc" "abc"`: an entity tag read
/// by strength, locally. No `W/` prefix is a strong
/// validator (same tag, byte-for-byte same representation);
/// the case-sensitive `W/` marks a weak one (semantically
/// equivalent, maybe not identical, and unusable for byte
/// ranges). Two tags read by both comparison rules. The
/// opaque value is never echoed back.
fn try_etag(query: &str) -> Option<Answer> {
    let mut parts = query.split_whitespace();
    if !parts.next()?.eq_ignore_ascii_case("etag") {
        return None;
    }
    let tokens: Vec<&str> = parts.collect();
    if tokens.is_empty() || tokens.len() > 2 {
        return None;
    }
    // (weak, opaque value) for one well-formed tag.
    fn parse(t: &str) -> Option<(bool, &str)> {
        let (weak, rest) = match t.strip_prefix("W/") {
            Some(r) => (true, r),
            None => (false, t),
        };
        let inner = rest.strip_prefix('"')?.strip_suffix('"')?;
        // etagc: visible ASCII except the quote itself.
        if !inner
            .bytes()
            .all(|b| (0x21..=0x7e).contains(&b) && b != b'"')
        {
            return None;
        }
        Some((weak, inner))
    }
    if tokens.len() == 1 {
        let t = tokens[0];
        if t == "*" {
            return Some(Answer {
                text: "* \u{2014} not an ETag value".to_string(),
                detail: "etag * \u{2014} the star only appears in If-Match and If-None-Match, where it means any current representation; a response ETag always carries a quoted opaque value, optionally prefixed W/".to_string(),
            });
        }
        if t.starts_with("w/") {
            return Some(Answer {
                text: "lowercase w/ \u{2014} not a weak tag".to_string(),
                detail: "etag \u{2014} the weak prefix is case-sensitive W/; a lowercase w/ makes the whole value malformed, so caches may ignore the validator and revalidate or refetch instead of trusting it".to_string(),
            });
        }
        let (weak, inner) = match parse(t) {
            Some(v) => v,
            None => {
                // A bare token is the common trap: the quotes
                // are syntax, not decoration.
                if t.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                {
                    return Some(Answer {
                        text: "unquoted \u{2014} not an ETag value".to_string(),
                        detail: "etag \u{2014} the double quotes are part of the syntax, so a bare value is malformed and may be ignored; send it quoted for a strong tag, or with the case-sensitive W/ prefix for a weak one".to_string(),
                    });
                }
                return None;
            }
        };
        let (kind, rule) = if weak {
            ("weak", "same tag means semantically equivalent, not byte-for-byte identical, so it works for If-None-Match revalidation (a 304 when unchanged) but never for byte-range requests or If-Match edit-collision checks")
        } else {
            ("strong", "same tag guarantees byte-for-byte the same representation, so it serves If-None-Match revalidation, byte ranges, and If-Match edit-collision checks (a mismatch there is a 412)")
        };
        return Some(Answer {
            text: format!("valid {kind} ETag \u{2014} {}-character opaque value", inner.len()),
            detail: format!("etag {kind} \u{2014} {rule}; the value is opaque (a hash, a revision, a timestamp — the client must not read meaning into it) and is not echoed back here"),
        });
    }
    let (weak_a, a) = parse(tokens[0])?;
    let (weak_b, b) = parse(tokens[1])?;
    let same = a == b;
    let strong_match = same && !weak_a && !weak_b;
    let text = if strong_match {
        "match \u{2014} strong and weak comparison both pass".to_string()
    } else if same {
        "weak match only \u{2014} strong comparison fails".to_string()
    } else {
        "no match \u{2014} different opaque values".to_string()
    };
    Some(Answer {
        text,
        detail: "etag compare \u{2014} weak comparison (If-None-Match) only needs the opaque values equal, ignoring any W/ prefix; strong comparison (If-Match, byte ranges) also needs both tags strong, so one weak side fails it even when the values match; neither value is echoed back".to_string(),
    })
}

/// `ean 4006381333931` / `upc 03600029145` / `gtin
/// 10614141000019`: a barcode number checked locally, or
/// its missing check digit supplied when one digit short.
/// One rule serves every length: weights 3 and 1 alternate
/// from the rightmost data digit, and the check digit
/// fills the sum to a multiple of ten. The keyword picks
/// the length, so a 12-digit value is UPC-A data only
/// under `ean` (EAN-13 missing its check) and a full
/// UPC-A under `upc`/`gtin`; an 8-digit `upc` stays a
/// search, because that shape is a different encoding
/// whose check digit is computed on an expanded form.
fn try_barcode(query: &str) -> Option<Answer> {
    let (keyword, rest) = query.split_once(char::is_whitespace)?;
    let kind = if keyword.eq_ignore_ascii_case("ean") {
        "ean"
    } else if keyword.eq_ignore_ascii_case("upc") {
        "upc"
    } else if keyword.eq_ignore_ascii_case("gtin") {
        "gtin"
    } else {
        return None;
    };
    let compact: String = rest
        .chars()
        .filter(|c| *c != '-' && !c.is_whitespace())
        .collect();
    if compact.is_empty() || !compact.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    // (label, full length, value is one digit short)
    let (label, full_len, is_data) = match (kind, compact.len()) {
        ("ean", 7) => ("EAN-8", 8, true),
        ("ean", 8) => ("EAN-8", 8, false),
        ("ean", 12) => ("EAN-13", 13, true),
        ("ean", 13) => ("EAN-13", 13, false),
        ("upc", 11) => ("UPC-A", 12, true),
        ("upc", 12) => ("UPC-A", 12, false),
        ("gtin", 7) => ("GTIN-8", 8, true),
        ("gtin", 8) => ("GTIN-8", 8, false),
        ("gtin", 11) => ("GTIN-12", 12, true),
        ("gtin", 12) => ("GTIN-12", 12, false),
        ("gtin", 13) => ("GTIN-13", 13, false),
        ("gtin", 14) => ("GTIN-14", 14, false),
        _ => return None,
    };
    let data = if is_data {
        compact.as_str()
    } else {
        &compact[..full_len - 1]
    };
    let sum: u32 = data
        .bytes()
        .rev()
        .enumerate()
        .map(|(i, d)| u32::from(d - b'0') * if i % 2 == 0 { 3 } else { 1 })
        .sum();
    let expected = ((10 - sum % 10) % 10) as u8;
    if is_data {
        return Some(Answer {
            text: format!("{compact}{expected}"),
            detail: format!(
                "{label} \u{2014} check digit {expected} supplied: weights 3 and 1 alternate from the rightmost data digit and the check fills the sum to a multiple of ten; keep the number as text so leading zeros survive"
            ),
        });
    }
    let given = compact.as_bytes()[full_len - 1] - b'0';
    if given != expected {
        return Some(Answer {
            text: format!("check digit wrong \u{2014} expected {expected}, not {given}"),
            detail: format!(
                "{label} \u{2014} weights 3 and 1 alternate from the digit before the check digit; one wrong digit anywhere shows here, but which digit is wrong cannot be told from the check alone"
            ),
        });
    }
    Some(Answer {
        text: format!("valid {label} \u{2014} check digit {expected}"),
        detail: format!(
            "{label} \u{2014} check digit valid; it catches every single wrong digit and most neighbouring swaps (a swapped pair differing by 5 slips past), and a pass proves well-formed only, not that the number was assigned or licensed"
        ),
    })
}

/// `nosniff`, `nosniff script text/plain`, `nosniff style
/// text/css`, `x-content-type-options nosniff`: the one
/// defined value of that header, read locally. It has two
/// effects: script/style destinations are blocked when the
/// declared type does not match, and every other response
/// is taken at its declared type instead of being sniffed
/// toward HTML. Any other header value does nothing.
fn try_nosniff(query: &str) -> Option<Answer> {
    let tokens: Vec<&str> = query.split_whitespace().collect();
    let plain = || {
        Answer {
        text: "nosniff \u{2014} trust the declared Content-Type".to_string(),
        detail: "x-content-type-options \u{2014} the only defined value; scripts need a JavaScript MIME type and stylesheets exactly text/css or the response is blocked, and other responses (navigations included) are never sniffed toward HTML, so an uploaded text file cannot run as a page; the declared types themselves must be right, and there is no meta-element form".to_string(),
    }
    };
    match tokens.as_slice() {
        [kw] if kw.eq_ignore_ascii_case("nosniff") => Some(plain()),
        [kw, value] if kw.eq_ignore_ascii_case("x-content-type-options") => {
            if value.eq_ignore_ascii_case("nosniff") {
                Some(plain())
            } else if value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            {
                Some(Answer {
                    text: "not a defined value \u{2014} only nosniff does anything".to_string(),
                    detail: "x-content-type-options \u{2014} nosniff is the sole value the header defines, so any other spelling leaves MIME sniffing on and scripts/stylesheets unblocked by this header; check for a typo before trusting the protection".to_string(),
                })
            } else {
                None
            }
        }
        [kw, dest, mime] if kw.eq_ignore_ascii_case("nosniff") => {
            let mime = mime.split(';').next()?.to_ascii_lowercase();
            let (kind, rest) = mime.split_once('/')?;
            if kind.is_empty()
                || rest.is_empty()
                || !mime
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'.' | b'+'))
            {
                return None;
            }
            let (ok, need) = if dest.eq_ignore_ascii_case("script") {
                (
                    matches!(
                        mime.as_str(),
                        "text/javascript"
                            | "application/javascript"
                            | "application/ecmascript"
                            | "text/ecmascript"
                    ),
                    "a JavaScript MIME type (text/javascript)",
                )
            } else if dest.eq_ignore_ascii_case("style") {
                (mime == "text/css", "exactly text/css")
            } else {
                return None;
            };
            let dest = dest.to_ascii_lowercase();
            Some(Answer {
                text: if ok {
                    format!("allowed \u{2014} {mime} fits a {dest}")
                } else {
                    format!("blocked \u{2014} a {dest} needs {need}, not {mime}")
                },
                detail: format!(
                    "nosniff {dest} \u{2014} with the header set the declared type is final, so a mismatch is refused before the response runs or applies; fix the server's Content-Type mapping, since the file name's extension does not repair the header"
                ),
            })
        }
        _ => None,
    }
}

/// `luhn 79927398713` / `luhn digit 7992739871`: the mod-10
/// check digit card and IMEI numbers carry, read locally so
/// a number never goes into a validator website. Every
/// second digit from the right doubles (minus 9 over 9) and
/// the total must end in 0; that catches every single-digit
/// typo and almost every neighbouring swap (09/90 slips),
/// but one random number in ten passes, so a pass proves
/// only that the digits are consistent — never that the
/// number exists, is assigned, or belongs to the holder.
/// The number itself is never echoed back.
fn try_luhn(query: &str) -> Option<Answer> {
    let mut parts = query.split_whitespace();
    if !parts.next()?.eq_ignore_ascii_case("luhn") {
        return None;
    }
    let rest: Vec<&str> = parts.collect();
    let (supply, groups) = match rest.split_first() {
        Some((kw, tail)) if kw.eq_ignore_ascii_case("digit") => (true, tail),
        _ => (false, rest.as_slice()),
    };
    if groups.is_empty() {
        return None;
    }
    let mut digits: Vec<u32> = Vec::new();
    for group in groups {
        for part in group.split('-') {
            if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            digits.extend(part.bytes().map(|b| u32::from(b - b'0')));
        }
    }
    if !(2..=32).contains(&digits.len()) {
        return None;
    }
    // Sum as if a check digit sat at the right end: with one
    // present it is the undoubled last digit; to supply one,
    // the payload's own last digit is the first doubled.
    let sum = |double_first: bool| -> u32 {
        digits
            .iter()
            .rev()
            .enumerate()
            .map(|(i, d)| {
                if (i % 2 == 1) != double_first {
                    let doubled = d * 2;
                    if doubled > 9 {
                        doubled - 9
                    } else {
                        doubled
                    }
                } else {
                    *d
                }
            })
            .sum()
    };
    let detail = "luhn \u{2014} every second digit from the right doubles (minus 9 when over 9) and the total must end in 0; that catches every single-digit typo and almost every neighbouring swap (09 swapped with 90 slips through), but about one random number in ten passes, so this proves the digits agree with each other, never that the number exists, is assigned, or is yours to use; the number is not echoed back".to_string();
    if supply {
        let check = (10 - sum(true) % 10) % 10;
        return Some(Answer {
            text: format!("check digit {check}"),
            detail,
        });
    }
    let expected = (10 - (sum(false) - digits[digits.len() - 1]) % 10) % 10;
    let all_zero = digits.iter().all(|d| *d == 0);
    let text = if all_zero {
        "passes the arithmetic \u{2014} all zeros, so no real number".to_string()
    } else if sum(false) % 10 == 0 {
        format!(
            "passes Luhn \u{2014} {} digits, check digit {}",
            digits.len(),
            digits[digits.len() - 1]
        )
    } else {
        format!("fails Luhn \u{2014} the last digit should be {expected}")
    };
    Some(Answer { text, detail })
}

/// `issn 0378-5955`: a serial's eight characters — seven
/// digits plus a mod-11 check character (weights 8 down to
/// 2, X for 10, X only in last place). Print and online
/// editions carry separate ISSNs (`eissn` reads the same
/// way), and the linking ISSN is one of them, so the
/// keyword never changes the arithmetic. A pass proves
/// well-formed only, never that the number was assigned.
fn try_issn(query: &str) -> Option<Answer> {
    let mut parts = query.split_whitespace();
    let kw = parts.next()?;
    if !kw.eq_ignore_ascii_case("issn") && !kw.eq_ignore_ascii_case("eissn") {
        return None;
    }
    let rest: Vec<&str> = parts.collect();
    let (supply, groups) = match rest.split_first() {
        Some((word, tail)) if word.eq_ignore_ascii_case("digit") => (true, tail),
        _ => (false, rest.as_slice()),
    };
    if groups.is_empty() {
        return None;
    }
    let mut chars: Vec<char> = Vec::new();
    for group in groups {
        for part in group.split('-') {
            if part.is_empty()
                || !part
                    .chars()
                    .all(|c| c.is_ascii_digit() || c.eq_ignore_ascii_case(&'x'))
            {
                return None;
            }
            chars.extend(part.chars());
        }
    }
    let want = if supply { 7 } else { 8 };
    if chars.len() != want || !chars[..7].iter().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let sum: u32 = chars[..7]
        .iter()
        .enumerate()
        .map(|(i, c)| c.to_digit(10).unwrap_or(0) * (8 - i as u32))
        .sum();
    let expected = (11 - sum % 11) % 11;
    let expected_char = if expected == 10 {
        'X'
    } else {
        char::from_digit(expected, 10).unwrap_or('0')
    };
    let detail = "issn \u{2014} seven digits weighted 8 down to 2, the check character makes the total divide by 11, with X standing for 10 in last place only; print and online editions have separate ISSNs and the linking ISSN is one of them; that catches every single mistyped digit and neighbouring swap, but a pass proves the number is well formed, never that it was assigned to a publication".to_string();
    if supply {
        return Some(Answer {
            text: format!("check character {expected_char}"),
            detail,
        });
    }
    let given = chars[7].to_ascii_uppercase();
    let text = if given == expected_char {
        format!("valid ISSN \u{2014} check character {expected_char}")
    } else {
        format!("invalid ISSN \u{2014} the last character should be {expected_char}")
    };
    Some(Answer { text, detail })
}

/// `orcid 0000-0002-1825-0097`: a researcher's sixteen
/// characters — fifteen digits plus an ISO 7064 MOD 11-2
/// check character (add each digit to the running total and
/// double, X for 10 in last place only). All sixteen
/// characters are required, leading zeros included, and the
/// full URI form reads too. No personal information is
/// encoded in the number, and a pass proves well-formed
/// only, never that the iD was issued or is whose it claims.
fn try_orcid(query: &str) -> Option<Answer> {
    let mut parts = query.split_whitespace();
    if !parts.next()?.eq_ignore_ascii_case("orcid") {
        return None;
    }
    let rest: Vec<&str> = parts.collect();
    let (supply, groups) = match rest.split_first() {
        Some((word, tail)) if word.eq_ignore_ascii_case("digit") => (true, tail),
        _ => (false, rest.as_slice()),
    };
    if groups.is_empty() {
        return None;
    }
    let mut chars: Vec<char> = Vec::new();
    for group in groups {
        let group = group
            .strip_prefix("https://orcid.org/")
            .or_else(|| group.strip_prefix("http://orcid.org/"))
            .unwrap_or(group);
        for part in group.split('-') {
            if part.is_empty()
                || !part
                    .chars()
                    .all(|c| c.is_ascii_digit() || c.eq_ignore_ascii_case(&'x'))
            {
                return None;
            }
            chars.extend(part.chars());
        }
    }
    let want = if supply { 15 } else { 16 };
    if chars.len() != want || !chars[..15].iter().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let mut total: u32 = 0;
    for c in &chars[..15] {
        total = (total + c.to_digit(10).unwrap_or(0)) * 2;
    }
    let expected = (12 - total % 11) % 11;
    let expected_char = if expected == 10 {
        'X'
    } else {
        char::from_digit(expected, 10).unwrap_or('0')
    };
    let detail = "orcid \u{2014} fifteen digits plus a MOD 11-2 check character (add each digit to the running total and double it; X stands for 10 in last place only), all sixteen characters required with leading zeros kept, written in four hyphenated groups; no personal information is encoded in the number, and a pass proves it is well formed, never that the iD was issued or belongs to the person named".to_string();
    if supply {
        return Some(Answer {
            text: format!("check character {expected_char}"),
            detail,
        });
    }
    let given = chars[15].to_ascii_uppercase();
    let text = if given == expected_char {
        format!("valid ORCID iD \u{2014} check character {expected_char}")
    } else {
        format!("invalid ORCID iD \u{2014} the last character should be {expected_char}")
    };
    Some(Answer { text, detail })
}

/// `vin 1HGCM82633A004352`: a vehicle identification
/// number's position-9 check character — letters read by a
/// fixed table (I, O and Q never appear, so they cannot be
/// misread as 1 or 0), each position weighted, the sum
/// mod 11 with 10 written X. The check is mandatory on
/// North American vehicles and optional in some other
/// markets, so a mismatch there is a warning to check the
/// documents, not proof of a fake; the number itself is
/// never echoed back.
fn try_vin(query: &str) -> Option<Answer> {
    let tokens: Vec<&str> = query.split_whitespace().collect();
    let [kw, value] = tokens.as_slice() else {
        return None;
    };
    if !kw.eq_ignore_ascii_case("vin") {
        return None;
    }
    let chars: Vec<char> = value.chars().collect();
    if chars.len() != 17 || !chars.iter().all(|c| c.is_ascii_alphanumeric()) {
        return None;
    }
    let detail = "vin \u{2014} position 9 is a check character: letters read by a fixed table, positions weighted 8 7 6 5 4 3 2 10 0 9 8 7 6 5 4 3 2, the sum mod 11 with 10 written X; I, O and Q never appear, so they cannot be misread as 1 or 0; the check is mandatory on North American vehicles and optional in some other markets, so a mismatch there means check the documents, not proof of a fake, and a pass proves the characters agree, never that the vehicle exists or matches".to_string();
    if let Some(bad) = chars
        .iter()
        .map(|c| c.to_ascii_uppercase())
        .find(|c| matches!(c, 'I' | 'O' | 'Q'))
    {
        return Some(Answer {
            text: format!("invalid VIN \u{2014} {bad} is never used in one"),
            detail,
        });
    }
    fn value_of(c: char) -> u32 {
        match c.to_ascii_uppercase() {
            '0'..='9' => c.to_digit(10).unwrap_or(0),
            'A' | 'J' => 1,
            'B' | 'K' | 'S' => 2,
            'C' | 'L' | 'T' => 3,
            'D' | 'M' | 'U' => 4,
            'E' | 'N' | 'V' => 5,
            'F' | 'W' => 6,
            'G' | 'P' | 'X' => 7,
            'H' | 'Y' => 8,
            _ => 9, // R, Z; I/O/Q already returned above
        }
    }
    const WEIGHTS: [u32; 17] = [8, 7, 6, 5, 4, 3, 2, 10, 0, 9, 8, 7, 6, 5, 4, 3, 2];
    let sum: u32 = chars
        .iter()
        .zip(WEIGHTS)
        .map(|(c, w)| value_of(*c) * w)
        .sum();
    let expected = match sum % 11 {
        10 => 'X',
        n => char::from_digit(n, 10).unwrap_or('0'),
    };
    let given = chars[8].to_ascii_uppercase();
    let text = if given == expected {
        format!("valid VIN \u{2014} check character {expected}")
    } else {
        format!("check character mismatch \u{2014} position 9 should be {expected}")
    };
    Some(Answer { text, detail })
}

/// `sec-fetch-site cross-site` and its three siblings: the
/// fetch-metadata headers a browser sets itself (the `Sec-`
/// prefix makes them forbidden, so page code cannot forge
/// them) telling a server where a request came from and
/// what it is for, so the server can refuse cross-site
/// requests for its own resources. Site is the relationship
/// (same-origin / same-site / cross-site / none for a typed
/// URL or bookmark), mode how the response may be used,
/// dest what will consume it, and user is only ever `?1`,
/// on a user-activated navigation. The headers ride only on
/// potentially trustworthy URLs, and an unrecognized site
/// or mode value is one a server is told to ignore, so it
/// is named as such instead of guessed at.
fn try_fetch_meta(query: &str) -> Option<Answer> {
    let tokens: Vec<&str> = query.split_whitespace().collect();
    let [kw, value] = tokens.as_slice() else {
        return None;
    };
    let kw = kw.to_ascii_lowercase();
    let value = value.to_ascii_lowercase();
    let shared = "fetch metadata \u{2014} the browser sets these itself and page code cannot forge a Sec- header, so a server can refuse requests that arrive cross-site for its own resources (403 by default); they ride only on potentially trustworthy URLs, so their absence on plain HTTP proves nothing";
    let (text, detail) = match (kw.as_str(), value.as_str()) {
        ("sec-fetch-site", "same-origin") => (
            "same-origin \u{2014} the page and the resource share scheme, host and port",
            "sec-fetch-site \u{2014} the request came from the resource's own origin, the case a server usually allows by default",
        ),
        ("sec-fetch-site", "same-site") => (
            "same-site \u{2014} same site and scheme, a different origin",
            "sec-fetch-site \u{2014} a sibling subdomain (or another port) sent it: trusted more than a stranger, but it is not your own origin, so check dest/mode before allowing anything sensitive",
        ),
        ("sec-fetch-site", "cross-site") => (
            "cross-site \u{2014} a different site sent this request",
            "sec-fetch-site \u{2014} another site's page asked for your resource; for anything not meant to be embedded or called cross-site, refusing here is the defense the header exists for",
        ),
        ("sec-fetch-site", "none") => (
            "none \u{2014} the user asked directly, no page sent it",
            "sec-fetch-site \u{2014} a typed address, a bookmark or a dropped file; blocking none breaks direct visits, so allow it for navigations and let dest/mode judge the rest",
        ),
        ("sec-fetch-mode", "cors") => (
            "cors \u{2014} the response is readable only with CORS permission",
            "sec-fetch-mode \u{2014} a cross-origin fetch or module load; without the right Access-Control-Allow-Origin the page cannot read the response, though the request still arrived",
        ),
        ("sec-fetch-mode", "no-cors") => (
            "no-cors \u{2014} sent cross-origin, response unreadable to the page",
            "sec-fetch-mode \u{2014} the classic embed shape (image, classic script, form post): the page cannot read the reply, but a state-changing request still lands, which is why site is checked too",
        ),
        ("sec-fetch-mode", "same-origin") => (
            "same-origin \u{2014} the fetch was restricted to its own origin",
            "sec-fetch-mode \u{2014} the page itself refused any cross-origin target, so this request never left its origin",
        ),
        ("sec-fetch-mode", "navigate") => (
            "navigate \u{2014} a page navigation, not a subresource",
            "sec-fetch-mode \u{2014} the browser is loading a document (typed, clicked or framed); pair it with dest document/iframe and site before deciding",
        ),
        ("sec-fetch-mode", "websocket") => (
            "websocket \u{2014} a WebSocket handshake",
            "sec-fetch-mode \u{2014} the upgrade request for a socket; cross-site here is the cross-site WebSocket hijacking shape, so check site/origin before accepting",
        ),
        ("sec-fetch-user", "?1") => (
            "?1 \u{2014} the user activated this navigation",
            "sec-fetch-user \u{2014} sent only on a user-activated navigation (a click, not a script redirect) and only ever as ?1; its absence on a navigation means no user gesture caused it",
        ),
        ("sec-fetch-user", "?0") => (
            "?0 is never sent \u{2014} the header is absent instead",
            "sec-fetch-user \u{2014} the only value ever sent is ?1, on a user-activated navigation; a server seeing ?0 is not looking at a real browser header",
        ),
        ("sec-fetch-dest", dest) => {
            let what = match dest {
                "empty" => "a fetch/XHR call with no element behind it",
                "document" => "a top-level page load",
                "iframe" => "a page loaded inside a frame",
                "image" => "an image element or background",
                "script" => "a script element or worker import",
                "style" => "a stylesheet",
                "font" => "a web font",
                "audio" => "an audio element",
                "video" => "a video element",
                "worker" => "a dedicated worker script",
                "embed" => "an embed element",
                "object" => "an object element",
                "manifest" => "a web app manifest",
                "track" => "a text track (captions)",
                _ => return None,
            };
            return Some(Answer {
                text: format!("{dest} \u{2014} {what}"),
                detail: format!(
                    "sec-fetch-dest \u{2014} what will consume the response, so a server can serve an image to an image and refuse the same URL to a document; {shared}"
                ),
            });
        }
        ("sec-fetch-site" | "sec-fetch-mode", other)
            if !other.is_empty()
                && other
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-') =>
        {
            return Some(Answer {
                text: "not a defined value \u{2014} a server should ignore it".to_string(),
                detail: format!(
                    "{kw} \u{2014} this is not one of the values the header defines, and servers are told to ignore an unrecognized one rather than guess, so it grants and proves nothing; {shared}"
                ),
            });
        }
        _ => return None,
    };
    Some(Answer {
        text: text.to_string(),
        detail: format!("{detail}; {shared}"),
    })
}

/// `clear-site-data "cookies", "storage"`: a Clear-Site-Data
/// response header value read locally — what each quoted
/// directive wipes, and the traps that make a logout clear
/// nothing (unquoted values fail parsing, plain HTTP and
/// credential-less requests are ignored, a service-worker
/// response clears nothing).
fn try_clear_site_data(query: &str) -> Option<Answer> {
    let (kw, rest) = query.split_once(char::is_whitespace)?;
    if !kw.eq_ignore_ascii_case("clear-site-data") {
        return None;
    }
    let mut names: Vec<&str> = Vec::new();
    let mut unquoted = false;
    for token in rest.split(|c: char| c == ',' || c.is_whitespace()) {
        if token.is_empty() {
            continue;
        }
        let bare = token.strip_prefix('"').and_then(|t| t.strip_suffix('"'));
        if bare.is_none() {
            unquoted = true;
        }
        let value = bare.unwrap_or(token);
        let name = match value.to_ascii_lowercase().as_str() {
            "cache" => "cache",
            "cookies" => "cookies",
            "storage" => "storage",
            "executioncontexts" => "executionContexts",
            "clienthints" => "clientHints",
            "prefetchcache" => "prefetchCache",
            "prerendercache" => "prerenderCache",
            "*" => "*",
            other
                if !other.is_empty()
                    && other.bytes().all(|b| b.is_ascii_alphabetic() || b == b'-') =>
            {
                return Some(Answer {
                    text: "not a defined directive \u{2014} it clears nothing".to_string(),
                    detail: "clear-site-data \u{2014} unknown directives are ignored, so a typo here leaves the data in place; the defined names are \"cache\", \"cookies\", \"storage\", \"executionContexts\", \"clientHints\", \"prefetchCache\", \"prerenderCache\" and \"*\", each quoted".to_string(),
                });
            }
            _ => return None,
        };
        if !names.contains(&name) {
            names.push(name);
        }
    }
    if names.is_empty() {
        return None;
    }
    let what = |name: &str| {
        match name {
        "cache" => "the HTTP cache for the origin (some cached replies survive until a reload)",
        "cookies" => "every cookie for the registered domain and all subdomains, plus HTTP auth credentials",
        "storage" => "local/session storage, IndexedDB, Cache Storage and service-worker registrations for the origin",
        "executionContexts" => "reload every open tab/frame of the origin \u{2014} no current browser implements it, so it does nothing today",
        "clientHints" => "stored client-hint preferences (also cleared by \"cache\", \"cookies\" or \"*\")",
        "prefetchCache" => "speculation-rules prefetch caches for the referrer origin",
        "prerenderCache" => "speculation-rules prerender caches for the referrer origin",
        _ => "everything, including directive types added later \u{2014} not shorthand for the named list",
    }
    };
    let text = if names.len() == 1 {
        format!("\"{}\" \u{2014} clears {}", names[0], what(names[0]))
    } else {
        let list: Vec<String> = names.iter().map(|n| format!("\"{n}\"")).collect();
        format!("clears {}", list.join(" + "))
    };
    let parts: Vec<String> = names
        .iter()
        .map(|n| format!("\"{n}\" clears {}", what(n)))
        .collect();
    let quote_note = if unquoted {
        "typed here without quotes is fine, but in the real header every directive must be a quoted string \u{2014} Clear-Site-Data: cookies fails parsing and clears nothing; "
    } else {
        "every directive must stay a quoted string in the header, unquoted clears nothing; "
    };
    Some(Answer {
        text,
        detail: format!(
            "clear-site-data \u{2014} {}; {quote_note}honoured only on HTTPS responses to credentialed requests, acted on before the response renders, and a response served by a service worker clears nothing, so send it on the logout response itself",
            parts.join("; ")
        ),
    })
}

/// `vary Accept-Encoding, Origin`: a Vary header value read
/// by which request headers join the cache key. A missing
/// Vary: Origin is the cache-poisoning trap (one origin's
/// CORS reply served to another); `*` never matches, and
/// per-user headers fragment a shared cache instead of
/// protecting the reply.
fn try_vary(query: &str) -> Option<Answer> {
    let (kw, rest) = query.split_once(char::is_whitespace)?;
    if !kw.eq_ignore_ascii_case("vary") {
        return None;
    }
    let mut names: Vec<String> = Vec::new();
    for token in rest.split(|c: char| c == ',' || c.is_whitespace()) {
        if token.is_empty() {
            continue;
        }
        if token == "*" {
            if !names.is_empty() {
                return None;
            }
            names.push("*".to_string());
            continue;
        }
        if names.iter().any(|n| n == "*")
            || token.len() > 64
            || !token.bytes().all(|b| {
                b.is_ascii_alphanumeric()
                    || matches!(
                        b,
                        b'!' | b'#'
                            | b'$'
                            | b'%'
                            | b'&'
                            | b'\''
                            | b'*'
                            | b'+'
                            | b'-'
                            | b'.'
                            | b'^'
                            | b'_'
                            | b'`'
                            | b'|'
                            | b'~'
                    )
            })
            || token.bytes().next().is_some_and(|b| b.is_ascii_digit())
        {
            return None;
        }
        let canon = match token.to_ascii_lowercase().as_str() {
            "accept-encoding" => "Accept-Encoding".to_string(),
            "accept" => "Accept".to_string(),
            "accept-language" => "Accept-Language".to_string(),
            "origin" => "Origin".to_string(),
            "user-agent" => "User-Agent".to_string(),
            "cookie" => "Cookie".to_string(),
            "authorization" => "Authorization".to_string(),
            "referer" => "Referer".to_string(),
            "sec-ch-ua-mobile" => "Sec-CH-UA-Mobile".to_string(),
            _ => token.to_string(),
        };
        if !names.iter().any(|n| n.eq_ignore_ascii_case(&canon)) {
            names.push(canon);
        }
    }
    if names.is_empty() || names.len() > 8 {
        return None;
    }
    if names[0] == "*" {
        return Some(Answer {
            text: "* \u{2014} never a cache match, revalidate every time".to_string(),
            detail: "vary \u{2014} the reply depended on something outside the request headers (such as the client address), so a stored copy must be revalidated with the origin before any reuse and many caches skip storing it; Cache-Control: no-store or private states that intent more plainly".to_string(),
        });
    }
    let what = |name: &str| {
        match name {
        "Accept-Encoding" => "one cached copy per compression the client offered (gzip, br, identity), so a Brotli body is never served to a gzip-only client",
        "Accept" => "one cached copy per media type the client asked for (HTML, JSON, an image format)",
        "Accept-Language" => "one cached copy per language preference string, which fragments fast unless values are normalized to the languages actually served",
        "Origin" => "one cached copy per calling origin, required whenever Access-Control-Allow-Origin echoes the request Origin \u{2014} without it one origin's CORS reply can be served to another and refused there",
        "User-Agent" => "one cached copy per full browser string, which fragments badly; a two-value client hint or separate URLs cache far better",
        "Cookie" => "one cached copy per exact cookie string, so nearly every signed-in user gets a private entry in a shared cache \u{2014} Cache-Control: private is the plainer tool",
        "Authorization" => "one cached copy per credential, which fragments a shared cache and keeps per-user replies in it \u{2014} Cache-Control: private is the plainer tool",
        "Referer" => "one cached copy per referring page address",
        "Sec-CH-UA-Mobile" => "one cached copy per mobile hint value, plus one for clients that send no hint at all",
        _ => "one cached copy per distinct value of that request header, including requests that omit it",
    }
    };
    let text = if names.len() == 1 {
        format!("{} \u{2014} separate cached copy per value", names[0])
    } else {
        format!("separate cached copies per {}", names.join(" + "))
    };
    let parts: Vec<String> = names.iter().map(|n| format!("{n}: {}", what(n))).collect();
    Some(Answer {
        text,
        detail: format!(
            "vary \u{2014} {}; the cache key is method + URL + these request-header values (absent counts as a value), variants multiply across headers, and every reply for the URL \u{2014} errors and 304s included \u{2014} must carry the same Vary list or the unlisted reply matches everyone",
            parts.join("; ")
        ),
    })
}

/// `x-xss-protection 1; mode=block`: the deprecated reflected-XSS
/// auditor header read locally. The auditor itself could create
/// vulnerabilities in safe pages, so `0` beside a strong CSP is
/// the modern setting; `1` alone (sanitize) is the risky form.
fn try_xss_protection(query: &str) -> Option<Answer> {
    let (kw, rest) = query.split_once(char::is_whitespace)?;
    if !kw
        .trim_end_matches(':')
        .eq_ignore_ascii_case("x-xss-protection")
    {
        return None;
    }
    let value = rest.trim().strip_prefix(':').unwrap_or(rest.trim()).trim();
    if value.is_empty() || value.contains(char::is_whitespace) && !value.contains(';') {
        return None;
    }
    // Spaces are only tolerated around the `;` separator.
    let compact: String = value.chars().filter(|c| !c.is_whitespace()).collect();
    if compact.is_empty() || compact.len() > 512 {
        return None;
    }
    let lower = compact.to_ascii_lowercase();
    let deprecated = "x-xss-protection \u{2014} deprecated and non-standard: modern protection is a Content-Security-Policy that disables inline script, and the old auditor could itself create XSS holes in safe pages by stripping scripts it guessed were reflected";
    let (text, detail) = match lower.as_str() {
        "0" => (
            "0 \u{2014} XSS filtering off (the modern setting)".to_string(),
            format!("{deprecated}; off is deliberate here, not a missing protection, provided CSP carries the real defence"),
        ),
        "1" => (
            "1 \u{2014} sanitize on reflected XSS (deprecated)".to_string(),
            format!("{deprecated}; sanitize mode is the risky form \u{2014} it removes guessed-unsafe parts and can leave the rest running in a state the page never wrote, so prefer 0 with CSP, or 1; mode=block for very old clients"),
        ),
        "1;mode=block" => (
            "1; mode=block \u{2014} block rendering on reflected XSS (deprecated)".to_string(),
            format!("{deprecated}; blocking avoids the sanitize trap, but a page that can be framed may leak through side channels whether it was blocked, so frame-ancestors still matters"),
        ),
        _ if lower.starts_with("1;report=") => {
            let uri = &compact["1;report=".len()..];
            if uri.is_empty()
                || !(uri.starts_with("https://") || uri.starts_with("http://") || uri.starts_with('/'))
            {
                return None;
            }
            (
                "1; report=\u{2026} \u{2014} sanitize and report (deprecated)".to_string(),
                format!("{deprecated}; the report form was engine-specific, reuses the old CSP report-uri channel, and keeps the risky sanitize behaviour \u{2014} the reporting address is never echoed back"),
            )
        }
        _ if !compact.contains(char::is_whitespace) => (
            "not a defined value \u{2014} no reliable filtering".to_string(),
            format!("{deprecated}; only 0, 1, 1; mode=block and 1; report=<uri> were ever defined, so any other spelling is ignored or guessed at \u{2014} check for a typo before trusting it"),
        ),
        _ => return None,
    };
    Some(Answer { text, detail })
}

/// `doi 10.1000/182`: a digital object identifier read by
/// its two parts and answered as its resolver link,
/// locally. The prefix is the directory indicator `10.`
/// plus the registrant code (sub-elements dotted), the
/// suffix is whatever that registrant chose — slashes,
/// parentheses and semicolons included, so only the first
/// slash splits. ASCII case does not matter, the string
/// is opaque (nothing about the work can be read from
/// it), and there is no check digit, so a typo cannot be
/// caught here: well formed never means registered. The
/// `doi:` and resolver-URL spellings read the same.
fn try_doi(query: &str) -> Option<Answer> {
    let mut parts = query.split_whitespace();
    if !parts.next()?.eq_ignore_ascii_case("doi") {
        return None;
    }
    let value = parts.next()?;
    if parts.next().is_some() || value.len() > 512 {
        return None;
    }
    let lower = value.to_ascii_lowercase();
    let name = [
        "https://doi.org/",
        "http://doi.org/",
        "https://dx.doi.org/",
        "http://dx.doi.org/",
        "doi:",
    ]
    .iter()
    .find_map(|pre| lower.starts_with(pre).then(|| &value[pre.len()..]))
    .unwrap_or(value);
    let (prefix, suffix) = name.split_once('/')?;
    let registrant = prefix.strip_prefix("10.")?;
    let mut segments = registrant.split('.');
    let first = segments.next()?;
    if first.len() < 4
        || !first.bytes().all(|b| b.is_ascii_digit())
        || !segments.all(|seg| !seg.is_empty() && seg.bytes().all(|b| b.is_ascii_digit()))
        || suffix.is_empty()
        || !suffix.chars().all(|c| c.is_ascii_graphic())
    {
        return None;
    }
    // The link form percent-encodes the bytes a URL cannot
    // carry raw; the name itself is unchanged.
    let mut link = String::from("https://doi.org/");
    for &b in name.as_bytes() {
        if b.is_ascii_alphanumeric()
            || matches!(b, b'-' | b'.' | b'_' | b'~' | b'/' | b'(' | b')' | b';')
        {
            link.push(b as char);
        } else {
            link.push_str(&format!("%{b:02X}"));
        }
    }
    Some(Answer {
        text: link,
        detail: format!(
            "doi \u{2014} prefix {prefix} (10. marks a DOI, {registrant} is the registrant who assigned it) and suffix {suffix}, chosen by that registrant and unique only under this prefix; ASCII case does not matter, the name is opaque so nothing about the work, its owner or its date can be read from it, and there is no check digit, so this proves the shape only \u{2014} never that the DOI is registered or resolves"
        ),
    })
}

/// `content-encoding br`: the codings applied to a body,
/// read locally. The list is in the order they were
/// applied, so decoding runs right to left; compression
/// is not encryption, and `identity` (no coding) belongs
/// in Accept-Encoding, not here.
fn try_content_encoding(query: &str) -> Option<Answer> {
    let (kw, rest) = query.split_once(char::is_whitespace)?;
    if !kw
        .trim_end_matches(':')
        .eq_ignore_ascii_case("content-encoding")
    {
        return None;
    }
    let value = rest.trim().strip_prefix(':').unwrap_or(rest.trim()).trim();
    if value.is_empty() || value.len() > 128 || value.contains(';') {
        return None;
    }
    // Spaces are only tolerated around the commas.
    let mut tokens: Vec<String> = Vec::new();
    for part in value.split(',') {
        let token = part.trim().to_ascii_lowercase();
        if token.is_empty()
            || token.contains(char::is_whitespace)
            || !token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return None;
        }
        tokens.push(token);
    }
    if tokens.len() > 4 {
        return None;
    }
    fn note(token: &str) -> Option<&'static str> {
        Some(match token {
            "gzip" => "gzip (LZ77 with a 32-bit CRC), the widely supported coding",
            "x-gzip" => "x-gzip, the old alias servers should read as gzip",
            "deflate" => "deflate means the zlib wrapper around the deflate algorithm, not raw deflate bytes \u{2014} that mismatch is the classic broken-body trap",
            "br" => "br is Brotli",
            "zstd" => "zstd is Zstandard",
            "compress" => "compress is the old LZW coding most browsers no longer decode",
            "dcb" => "dcb is dictionary-compressed Brotli \u{2014} undecodable without the shared dictionary the client advertised",
            "dcz" => "dcz is dictionary-compressed Zstandard \u{2014} undecodable without the shared dictionary the client advertised",
            "identity" => "identity means no coding at all and should not be sent here \u{2014} it is an Accept-Encoding word; omit the header instead",
            _ => return None,
        })
    }
    let common = "Content-Type still names the original format, Content-Length counts the encoded bytes, compressing an already-compressed file (zip, jpeg) usually grows it, and compression is not encryption \u{2014} a shared cache also needs Vary: Accept-Encoding or one client's coding can be served to another";
    if tokens.iter().any(|t| note(t).is_none()) {
        let unknown: Vec<&str> = tokens
            .iter()
            .map(String::as_str)
            .filter(|t| note(t).is_none())
            .collect();
        return Some(Answer {
            text: format!("{} \u{2014} not a defined content coding", unknown.join(", ")),
            detail: format!("content-encoding \u{2014} a recipient that does not know a listed coding cannot recover the body at all, so an undefined or mistyped token (a charset like utf-8 is the usual one) breaks the response instead of being ignored; {common}"),
        });
    }
    let notes: Vec<&str> = tokens.iter().filter_map(|t| note(t)).collect();
    let text = if tokens.len() == 1 {
        match tokens[0].as_str() {
            "identity" => "identity \u{2014} no coding; omit the header".to_string(),
            "br" => "br \u{2014} body is Brotli-compressed".to_string(),
            "zstd" => "zstd \u{2014} body is Zstandard-compressed".to_string(),
            t => format!("{t} \u{2014} body is {t}-compressed"),
        }
    } else {
        let decode: Vec<&str> = tokens.iter().rev().map(String::as_str).collect();
        format!(
            "{} \u{2014} decode {} first, then {}",
            tokens.join(", "),
            decode[0],
            decode[1..].join(", then ")
        )
    };
    Some(Answer {
        text,
        detail: format!("content-encoding \u{2014} {}; listed in the order applied, so decoding runs right to left; {common}", notes.join("; ")),
    })
}

/// `content-disposition attachment; filename="a.pdf"`:
/// how a body is meant to be handled, read locally.
/// `inline` shows in the page (a filename there is only
/// the Save-as suggestion), `attachment` downloads,
/// `form-data` labels one multipart form part and must
/// carry a field name. `filename*` (RFC 5987 encoding)
/// wins over `filename` when both are understood;
/// percent escapes in plain `filename` are decoded by
/// some browsers and not others, and path separators
/// in a suggested name are flattened, never followed.
fn try_content_disposition(query: &str) -> Option<Answer> {
    let (kw, rest) = query.split_once(char::is_whitespace)?;
    if !kw
        .trim_end_matches(':')
        .eq_ignore_ascii_case("content-disposition")
    {
        return None;
    }
    let value = rest.trim().strip_prefix(':').unwrap_or(rest.trim()).trim();
    if value.is_empty() || value.len() > 256 {
        return None;
    }
    // Split on ';' outside quoted strings.
    let mut parts: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut chars = value.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                in_quotes = !in_quotes;
                cur.push(c);
            }
            '\\' if in_quotes => {
                cur.push(c);
                if let Some(n) = chars.next() {
                    cur.push(n);
                }
            }
            ';' if !in_quotes => parts.push(std::mem::take(&mut cur)),
            _ => cur.push(c),
        }
    }
    if in_quotes {
        return None;
    }
    parts.push(cur);
    let kind = parts[0].trim().to_ascii_lowercase();
    if kind.is_empty() || !kind.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
        return None;
    }
    let mut filename: Option<String> = None;
    let mut filename_star: Option<String> = None;
    let mut field_name: Option<String> = None;
    let mut unknown: Vec<String> = Vec::new();
    for part in &parts[1..] {
        let (name, raw) = part.split_once('=')?;
        let name = name.trim().to_ascii_lowercase();
        let raw = raw.trim();
        if name.is_empty() || raw.is_empty() {
            return None;
        }
        let unquoted = if raw.len() >= 2 && raw.starts_with('"') && raw.ends_with('"') {
            let mut out = String::new();
            let mut it = raw[1..raw.len() - 1].chars();
            while let Some(c) = it.next() {
                if c == '\\' {
                    out.push(it.next()?);
                } else {
                    out.push(c);
                }
            }
            out
        } else if raw.contains(char::is_whitespace) || raw.contains('"') {
            return None;
        } else {
            raw.to_string()
        };
        if unquoted.chars().any(char::is_control) {
            return None;
        }
        let slot = match name.as_str() {
            "filename" => &mut filename,
            "filename*" => &mut filename_star,
            "name" => &mut field_name,
            _ => {
                unknown.push(name);
                continue;
            }
        };
        if slot.is_some() {
            return None;
        }
        *slot = Some(unquoted);
    }
    // filename* is charset'language'percent-encoded.
    let mut star_decoded: Option<String> = None;
    let mut star_note = "";
    if let Some(star) = &filename_star {
        let mut seg = star.splitn(3, '\'');
        let charset = seg.next().unwrap_or("");
        let _lang = seg.next()?;
        let encoded = seg.next()?;
        if !charset.eq_ignore_ascii_case("utf-8") {
            star_note = "the filename* charset is not UTF-8, so browsers that only read UTF-8 there fall back to filename";
        } else {
            let bytes = encoded.as_bytes();
            let mut out: Vec<u8> = Vec::new();
            let mut i = 0;
            while i < bytes.len() {
                if bytes[i] == b'%' {
                    let hex = encoded.get(i + 1..i + 3)?;
                    out.push(u8::from_str_radix(hex, 16).ok()?);
                    i += 3;
                } else {
                    out.push(bytes[i]);
                    i += 1;
                }
            }
            star_decoded = Some(String::from_utf8(out).ok()?);
        }
    }
    let shown_name = star_decoded.clone().or_else(|| filename.clone());
    let mut notes: Vec<String> = Vec::new();
    if filename.is_some() && filename_star.is_some() {
        notes.push("both filename and filename* are present \u{2014} filename* wins where understood, filename is the fallback for the rest".to_string());
    }
    if let Some(n) = &shown_name {
        if n.contains('/') || n.contains('\\') {
            notes.push("the suggested name carries path separators \u{2014} browsers flatten them to underscores instead of following them into a folder".to_string());
        }
        if filename_star.is_none() && n.contains('%') {
            notes.push("percent escapes in plain filename are decoded by some browsers and left literal by others \u{2014} filename* is the defined way to carry such a name".to_string());
        }
    }
    if !star_note.is_empty() {
        notes.push(star_note.to_string());
    }
    if !unknown.is_empty() {
        notes.push(format!(
            "undefined parameter{} {} ignored",
            if unknown.len() == 1 { "" } else { "s" },
            unknown.join(", ")
        ));
    }
    let common = "quotes around a name are only needed when it holds spaces or specials; an HTML download attribute can override inline, but this header's filename overrides the name in that attribute";
    let text = match kind.as_str() {
        "inline" => match &shown_name {
            Some(n) => format!("inline \u{2014} shown in the page; {n} is only the Save-as suggestion"),
            None => "inline \u{2014} shown in the page (the default)".to_string(),
        },
        "attachment" => match &shown_name {
            Some(n) => format!("attachment \u{2014} downloaded, saved as {n}"),
            None => "attachment \u{2014} downloaded; the name comes from the address".to_string(),
        },
        "form-data" => match (&field_name, &shown_name) {
            (Some(f), Some(n)) => {
                format!("form-data \u{2014} one multipart part, field {f}, file {n}")
            }
            (Some(f), None) => format!("form-data \u{2014} one multipart part, field {f}"),
            (None, _) => {
                "form-data without a name \u{2014} broken; every form part must name its field"
                    .to_string()
            }
        },
        other => format!(
            "{other} \u{2014} not a defined disposition; browsers treat an unknown one as attachment"
        ),
    };
    if kind == "form-data" {
        notes.push("in a form part the filename is only indicative \u{2014} a receiver must strip any path, never overwrite blindly, and filename* is not allowed here".to_string());
    }
    let detail = if notes.is_empty() {
        format!("content-disposition \u{2014} {common}")
    } else {
        format!(
            "content-disposition \u{2014} {}; {common}",
            notes.join("; ")
        )
    };
    Some(Answer { text, detail })
}

/// `ulid 01ARZ3NDEKTSV4RRFFQ69G5FAV`: a sortable
/// identifier read locally. Twenty-six Crockford base32
/// characters (no I, L, O or U): the first ten are a
/// 48-bit Unix-millisecond timestamp, the last sixteen
/// 80 bits of randomness, so plain text sorting is time
/// sorting. Twenty-six characters could hold 130 bits,
/// so a first character past 7 overflows 128 bits and
/// is rejected. There is no check digit, so well-formed
/// never proves the time was honest or the id issued.
fn try_ulid(query: &str) -> Option<Answer> {
    let mut parts = query.split_whitespace();
    if !parts.next()?.eq_ignore_ascii_case("ulid") {
        return None;
    }
    let token = parts.next()?;
    if parts.next().is_some()
        || token.len() != 26
        || !token.bytes().all(|b| b.is_ascii_alphanumeric())
    {
        return None;
    }
    let upper = token.to_ascii_uppercase();
    if upper
        .bytes()
        .any(|b| matches!(b, b'I' | b'L' | b'O' | b'U'))
    {
        return Some(Answer {
            text: "not a valid ULID \u{2014} I, L, O and U are not in its alphabet".to_string(),
            detail: "ulid \u{2014} the Crockford base32 alphabet is 0123456789ABCDEFGHJKMNPQRSTVWXYZ: I and L are left out so they cannot be misread as 1, O so it cannot be misread as 0, and U to avoid accidental words; some decoders quietly read I/L as 1 and O as 0, which can turn a mistyped id into a different valid-looking one".to_string(),
        });
    }
    const ALPHABET: &[u8] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
    let value = |b: u8| ALPHABET.iter().position(|&c| c == b).map(|v| v as u64);
    let mut values = [0u64; 26];
    for (slot, b) in values.iter_mut().zip(upper.bytes()) {
        *slot = value(b)?;
    }
    if values[0] > 7 {
        return Some(Answer {
            text: "not a valid ULID \u{2014} the first character must be 0-7".to_string(),
            detail: "ulid \u{2014} 26 base32 characters hold 130 bits but a ULID is 128 bits, so the largest valid value starts with 7 (7ZZZZZZZZZZZZZZZZZZZZZZZZZ); anything past that overflows and conforming parsers reject it instead of wrapping the timestamp".to_string(),
        });
    }
    let ms = values[..10].iter().fold(0u64, |acc, v| acc * 32 + v);
    Some(Answer {
        text: format!("valid ULID \u{2014} created {}", format_utc_ms(ms as i64)),
        detail: "ulid \u{2014} the first 10 characters are a 48-bit Unix timestamp in milliseconds and the last 16 are 80 bits of randomness, so sorting ULIDs as plain text sorts them by creation time (within one millisecond only when the generator increments the randomness); small letters read the same, the time is whatever the generating clock claimed, and with no check digit a typo usually stays well-formed".to_string(),
    })
}

/// `snowflake 1888944671579078978 epoch 1288834974657`: a
/// 64-bit time-ordered id read by its fields, locally. The
/// layout is 1 sign bit (always 0), 41 bits of milliseconds
/// since a custom epoch, 10 bits of machine and 12 bits of
/// per-millisecond sequence — but the epoch is chosen by
/// whoever issued the id and is not stored in it, so without
/// `epoch <unix-ms>` only the offset is answered, never a
/// guessed date. Variants move the field widths, so this
/// reading is named as the common 41/10/12 layout.
fn try_snowflake(query: &str) -> Option<Answer> {
    let mut parts = query.split_whitespace();
    if !parts.next()?.eq_ignore_ascii_case("snowflake") {
        return None;
    }
    let parse = |t: &str| -> Option<u64> {
        if t.is_empty()
            || !t.bytes().all(|b| b.is_ascii_digit())
            || (t.len() > 1 && t.starts_with('0'))
        {
            return None;
        }
        t.parse().ok()
    };
    let id = parse(parts.next()?)?;
    if id > i64::MAX as u64 {
        return None;
    }
    let epoch = match (parts.next(), parts.next(), parts.next()) {
        (None, None, None) => None,
        (Some(word), Some(value), None) if word.eq_ignore_ascii_case("epoch") => {
            Some(parse(value)?)
        }
        _ => return None,
    };
    let offset = id >> 22;
    let machine = (id >> 12) & 0x3ff;
    let sequence = id & 0xfff;
    let text = match epoch {
        Some(epoch) => {
            let ms = i64::try_from(epoch.checked_add(offset)?).ok()?;
            format!(
                "created {} \u{2014} machine {machine}, sequence {sequence}",
                format_utc_ms(ms)
            )
        }
        None => {
            format!("{offset} ms after its epoch \u{2014} machine {machine}, sequence {sequence}")
        }
    };
    Some(Answer {
        text,
        detail: "snowflake \u{2014} the common layout is 41 bits of milliseconds since a custom epoch, 10 bits of machine (sometimes split 5+5) and 12 bits of sequence within that millisecond; the epoch is not stored in the id, so add epoch <unix-ms> for a date and never guess one, variants move the field widths, there is no check digit, and ids this size lose digits in a floating-point number so they must travel as text or a 64-bit integer".to_string(),
    })
}

/// `ksuid 0ujtsYcgvSTl8PAuAdqWYSMnLOv`: a K-sortable id read
/// locally, so its creation time needs no decoder website.
/// Twenty bytes (a big-endian second count from a 2014 epoch,
/// then 128 random bits) in 27 base62 characters, so plain
/// text sorting is time sorting; 27 characters hold more than
/// 160 bits, so a value past the 20-byte maximum is refused,
/// the all-zero id is the nil value, and there is no check
/// digit to catch a typo.
/// `alt-svc h3=":443"; ma=86400`: an alternative-service
/// advertisement read locally, so checking how a site
/// offers HTTP/3 (or why clients keep trying a dead
/// endpoint) needs no reference website. The authority
/// must be quoted with a mandatory port, an empty host
/// means the same host, `ma` defaults to 24 hours and
/// `ma=0` expires at once, `persist=1` is the only
/// defined persist value, and `clear` forgets every
/// stored alternative. The origin and URL never change:
/// the alternative must still authenticate as the origin.
fn try_alt_svc(query: &str) -> Option<Answer> {
    let (keyword, rest) = query.split_once(char::is_whitespace)?;
    if !keyword.eq_ignore_ascii_case("alt-svc") {
        return None;
    }
    let rest = rest.trim();
    if rest.eq_ignore_ascii_case("clear") {
        return Some(Answer {
            text: "forget every stored alternative service for this origin".to_string(),
            detail: "alt-svc \u{2014} clear invalidates all cached alternatives, so future connections go back to the original endpoint; it is the retraction to send before shutting an alternative down, since clients otherwise remember it for its full ma".to_string(),
        });
    }
    if rest.is_empty() || rest.len() > 512 {
        return None;
    }
    let mut read = Vec::new();
    let mut notes = Vec::new();
    for entry in rest.split(',') {
        let mut segments = entry.split(';');
        let main = segments.next()?.trim();
        let (proto, authority) = main.split_once('=')?;
        let proto = proto.trim();
        if proto.is_empty()
            || proto.len() > 32
            || !proto
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._/%".contains(&b))
        {
            return None;
        }
        let authority = authority.trim().strip_prefix('"')?.strip_suffix('"')?;
        let (host, port) = if let Some(v6) = authority.strip_prefix('[') {
            let (addr, tail) = v6.split_once(']')?;
            (format!("[{addr}]"), tail.strip_prefix(':')?)
        } else {
            let (host, port) = authority.rsplit_once(':')?;
            if host.contains(':') {
                return None;
            }
            (host.to_string(), port)
        };
        if !host.is_empty()
            && !host.starts_with('[')
            && !host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b))
        {
            return None;
        }
        let port: u32 = port.parse().ok()?;
        if port == 0 || port > 65_535 {
            return None;
        }
        let mut ma: Option<u64> = None;
        let mut persist = false;
        for segment in segments {
            let segment = segment.trim();
            if segment.is_empty() {
                continue;
            }
            let (name, value) = segment.split_once('=')?;
            let (name, value) = (name.trim(), value.trim());
            if name.eq_ignore_ascii_case("ma") {
                if ma.is_some() || value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                ma = Some(value.parse().ok()?);
            } else if name.eq_ignore_ascii_case("persist") {
                if value == "1" {
                    persist = true;
                } else {
                    notes.push("a persist value other than 1 is ignored");
                }
            } else if name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                && !name.is_empty()
            {
                notes.push("an undefined parameter is ignored");
            } else {
                return None;
            }
        }
        let named = match proto {
            "h3" => "HTTP/3".to_string(),
            "h2" => "HTTP/2".to_string(),
            "h2c" => "cleartext HTTP/2".to_string(),
            "http/1.1" => "HTTP/1.1".to_string(),
            other if other.starts_with("h3-") => format!("draft HTTP/3 ({other})"),
            other => format!("protocol {other}"),
        };
        let where_ = if host.is_empty() {
            format!("same host, port {port}")
        } else {
            format!("{host} port {port}")
        };
        let fresh = match ma {
            Some(0) => "expires at once, so it is not used".to_string(),
            Some(secs) => format!("remembered {}", plain_seconds(secs)),
            None => "remembered 1 day (the default)".to_string(),
        };
        let keep = if persist {
            ", kept across network changes"
        } else {
            ""
        };
        read.push(format!(
            "{named} alternative on {where_} \u{2014} {fresh}{keep}"
        ));
    }
    if read.is_empty() || read.len() > 8 {
        return None;
    }
    let mut detail = "alt-svc \u{2014} the server says this origin is also reachable at the alternative, for future connections only; the URL and origin never change and the alternative must still authenticate as the origin, so this is not a redirect. Entries are preferred in the order listed, ma counts from when the response was generated (its Age is subtracted), and without persist=1 a network change drops the entry".to_string();
    for note in notes {
        if !detail.contains(note) {
            detail.push_str("; ");
            detail.push_str(note);
        }
    }
    Some(Answer {
        text: read.join("; then "),
        detail,
    })
}

fn try_ksuid(query: &str) -> Option<Answer> {
    let mut parts = query.split_whitespace();
    if !parts.next()?.eq_ignore_ascii_case("ksuid") {
        return None;
    }
    let value = parts.next()?;
    if parts.next().is_some() || value.len() != 27 {
        return None;
    }
    let mut bytes = [0u8; 20];
    for ch in value.bytes() {
        let digit = match ch {
            b'0'..=b'9' => ch - b'0',
            b'A'..=b'Z' => ch - b'A' + 10,
            b'a'..=b'z' => ch - b'a' + 36,
            _ => return None,
        };
        let mut carry = u32::from(digit);
        for byte in bytes.iter_mut().rev() {
            let next = u32::from(*byte) * 62 + carry;
            *byte = (next & 0xff) as u8;
            carry = next >> 8;
        }
        if carry != 0 {
            return Some(Answer {
                text: "not a KSUID \u{2014} past the 20-byte maximum".to_string(),
                detail: "ksuid \u{2014} 27 base62 characters can hold more than the 20 bytes a KSUID has, so the largest valid spelling starts aWgE; anything past it overflows and is not a KSUID at all".to_string(),
            });
        }
    }
    if bytes == [0u8; 20] {
        return Some(Answer {
            text: "nil KSUID \u{2014} all zero, no creation time".to_string(),
            detail: "ksuid \u{2014} the all-zero value is the nil KSUID, the empty/unset marker; a real one carries a second count from 2014-05-13 plus 128 random bits in 27 base62 characters, so text sorting is time sorting, and there is no check digit".to_string(),
        });
    }
    let seconds = i64::from(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]));
    Some(Answer {
        text: format!(
            "valid KSUID \u{2014} created {}",
            format_utc_ms((1_400_000_000 + seconds) * 1000)
        ),
        detail: "ksuid \u{2014} 20 bytes: a big-endian second count from 2014-05-13, then 128 random bits, written as 27 base62 characters so plain text sorting is time sorting (one-second resolution, and only as honest as the generating clock); case matters, unlike a ULID, and there is no check digit, so a typo still reads as a different valid id".to_string(),
    })
}

/// `objectid 507f1f77bcf86cd799439011`: a 12-byte document
/// id read locally, so checking when a record was created
/// needs no decoder website. The first four bytes are a
/// big-endian second count since the Unix epoch, the next
/// five a per-process random value, the last three a
/// counter that starts random, so the counter is never a
/// record count; one-second resolution, the generating
/// clock's word, and no check digit.
fn try_objectid(query: &str) -> Option<Answer> {
    let mut parts = query.split_whitespace();
    if !parts.next()?.eq_ignore_ascii_case("objectid") {
        return None;
    }
    let value = parts.next()?;
    if parts.next().is_some() || value.len() != 24 {
        return None;
    }
    let mut bytes = [0u8; 12];
    for (i, pair) in value.as_bytes().chunks(2).enumerate() {
        let hi = char::from(pair[0]).to_digit(16)?;
        let lo = char::from(pair[1]).to_digit(16)?;
        bytes[i] = ((hi << 4) | lo) as u8;
    }
    if bytes == [0u8; 12] {
        return Some(Answer {
            text: "nil ObjectId \u{2014} all zero, no creation time".to_string(),
            detail: "objectid \u{2014} the all-zero value is the empty/unset marker; a real one carries a big-endian second count since the Unix epoch, a five-byte per-process random value and a three-byte counter in 24 hex characters, and there is no check digit".to_string(),
        });
    }
    let seconds = i64::from(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]));
    let counter = (u32::from(bytes[9]) << 16) | (u32::from(bytes[10]) << 8) | u32::from(bytes[11]);
    let tail_note = if bytes[4..].iter().all(|b| *b == 0) {
        "; the random and counter bytes are all zero, the shape of an id built from a time alone for range queries, not a minted record id"
    } else {
        ""
    };
    Some(Answer {
        text: format!(
            "valid ObjectId \u{2014} created {}, counter {counter}",
            format_utc_ms(seconds * 1000)
        ),
        detail: format!("objectid \u{2014} 12 bytes: a big-endian second count since the Unix epoch (one-second resolution, only as honest as the generating clock, and the unsigned count runs to 2106), then a five-byte random value drawn once per process, then a three-byte counter that starts at a random value, so the counter is never a record count; hex letter case does not matter, and there is no check digit, so a typo still reads as a different valid id{tail_note}"),
    })
}

/// `xid 9m4e2mr0ui3e8a215n4g`: a 12-byte time-ordered id
/// read locally. Four bytes of big-endian seconds since
/// the Unix epoch, a three-byte machine identifier, a
/// two-byte process id and a three-byte counter starting
/// at a random value, spelled as 20 lowercase base32hex
/// characters (`0`-`9`, `a`-`v`) so text sorting is time
/// sorting. Twenty characters hold 100 bits for 96 bits
/// of id, so the last character can only ever be `0` or
/// `g`; anything else, uppercase included, is not this
/// spelling and stays a search. There is no check digit.
fn try_xid(query: &str) -> Option<Answer> {
    let mut parts = query.split_whitespace();
    if !parts.next()?.eq_ignore_ascii_case("xid") {
        return None;
    }
    let value = parts.next()?;
    if parts.next().is_some() || value.len() != 20 {
        return None;
    }
    let mut acc: u128 = 0;
    for byte in value.bytes() {
        let digit = match byte {
            b'0'..=b'9' => u128::from(byte - b'0'),
            b'a'..=b'v' => u128::from(byte - b'a') + 10,
            _ => return None,
        };
        acc = (acc << 5) | digit;
    }
    if acc & 0xF != 0 {
        return None;
    }
    let bytes = (acc >> 4).to_be_bytes();
    let bytes = &bytes[4..];
    if bytes.iter().all(|b| *b == 0) {
        return Some(Answer {
            text: "nil XID \u{2014} all zero, no creation time".to_string(),
            detail: "xid \u{2014} the all-zero value is the empty/unset marker; a real one carries a big-endian second count since the Unix epoch, a three-byte machine identifier, a two-byte process id and a three-byte counter in 20 lowercase base32hex characters, and there is no check digit".to_string(),
        });
    }
    let seconds = i64::from(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]));
    let pid = (u32::from(bytes[7]) << 8) | u32::from(bytes[8]);
    let counter = (u32::from(bytes[9]) << 16) | (u32::from(bytes[10]) << 8) | u32::from(bytes[11]);
    Some(Answer {
        text: format!(
            "valid XID \u{2014} created {}, process {pid}, counter {counter}",
            format_utc_ms(seconds * 1000)
        ),
        detail: "xid \u{2014} 12 bytes: a big-endian second count since the Unix epoch (one-second resolution, only as honest as the generating clock), then a three-byte machine identifier, a two-byte process id and a three-byte counter that starts at a random value, so the counter is never a record count; the 20-character lowercase base32hex spelling (0-9 then a-v, so w-z never appear) sorts in time order, its last character can only be 0 or g, and there is no check digit, so a typo still reads as a different valid id".to_string(),
    })
}

/// `nanoid V1StGXR8_Z5jdHi6B-myT`: a short random
/// identifier read locally. The default form is 21
/// characters from a 64-symbol URL-friendly alphabet
/// (A-Za-z0-9_-), six random bits per character, 126
/// in all; size and alphabet can both be customized,
/// so another length in the same alphabet reads as a
/// possible custom size with its bit count. Nothing is
/// embedded: no time, no version, no check digit, and
/// the shape alone proves nothing about how the
/// randomness was produced.
fn try_nanoid(query: &str) -> Option<Answer> {
    let mut parts = query.split_whitespace();
    let keyword = parts.next()?;
    if !keyword.eq_ignore_ascii_case("nanoid") && !keyword.eq_ignore_ascii_case("nano-id") {
        return None;
    }
    let value = parts.next()?;
    if parts.next().is_some() || !(4..=64).contains(&value.len()) {
        return None;
    }
    if !value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return None;
    }
    let bits = value.len() * 6;
    if value.len() == 21 {
        return Some(Answer {
            text: "valid Nano ID shape \u{2014} 21 characters, 126 random bits at the default alphabet".to_string(),
            detail: "nanoid \u{2014} the default form is 21 characters from the 64-symbol URL-friendly alphabet A-Za-z0-9_- (six bits each, case matters, a leading - or _ is ordinary); nothing is embedded, so there is no creation time to read and ids do not sort by age, there is no check digit so a typo stays well-formed, and the shape alone proves nothing about the randomness behind it".to_string(),
        });
    }
    Some(Answer {
        text: format!(
            "possible custom-size Nano ID \u{2014} {} characters, {bits} random bits at the default alphabet",
            value.len()
        ),
        detail: "nanoid \u{2014} size and alphabet can both be customized, so a length other than the default 21 can still be one; at the default 64-symbol alphabet each character carries six bits, and fewer characters mean collisions arrive sooner, so a short id is a deliberate trade, never the default; nothing is embedded (no time, no check digit), and a custom alphabet would change the bit count".to_string(),
    })
}

/// `integrity-policy blocked-destinations=(script),
/// endpoints=(integrity-endpoint)`: an integrity policy
/// read locally, so checking why a script was blocked (or
/// why report-only sent nothing) needs no reference
/// website. The value is a structured-fields dictionary
/// of inner token lists; only `script` and `style`
/// destinations and the `inline` source are defined, and
/// endpoint names must be declared in a
/// `typeid user_01h2xcejqtf2nbrexx3vqjhp41`: a typed
/// identifier read locally — a lowercase type prefix, one
/// underscore, and a 128-bit UUID in 26 lowercase Crockford
/// base32 characters (no i, l, o or u). New ids wrap a
/// version 7 UUID, whose first 48 bits are a millisecond
/// timestamp, so plain text sorting is creation-time
/// sorting within one prefix; other UUID versions can be
/// encoded too and carry no such time here.
fn try_typeid(query: &str) -> Option<Answer> {
    let mut parts = query.split_whitespace();
    if !parts.next()?.eq_ignore_ascii_case("typeid") {
        return None;
    }
    let token = parts.next()?;
    if parts.next().is_some() || token.len() < 26 || token.len() > 90 {
        return None;
    }
    // The suffix is always the last 26 characters; a prefix
    // may itself contain underscores, so never split on the
    // first one.
    let (prefix, suffix) = if token.len() == 26 {
        ("", token)
    } else {
        // A multibyte character can straddle the split point;
        // that shape is a search, never a panic.
        if !token.is_char_boundary(token.len() - 26) {
            return None;
        }
        let (head, suffix) = token.split_at(token.len() - 26);
        (head.strip_suffix('_')?, suffix)
    };
    if !prefix.is_empty()
        && (prefix.len() > 63
            || !prefix.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
            || !prefix.as_bytes()[0].is_ascii_lowercase()
            || !prefix.as_bytes()[prefix.len() - 1].is_ascii_lowercase())
    {
        return None;
    }
    const ALPHABET: &[u8] = b"0123456789abcdefghjkmnpqrstvwxyz";
    let mut value: u128 = 0;
    for b in suffix.bytes() {
        let digit = ALPHABET.iter().position(|&c| c == b)? as u128;
        value = value.checked_mul(32)?.checked_add(digit)?;
    }
    let hex = format!("{value:032x}");
    let uuid = format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    );
    let version = (value >> 76) & 0xf;
    let variant_ok = (value >> 62) & 0x3 == 0b10;
    let who = if prefix.is_empty() {
        "no type prefix".to_string()
    } else {
        format!("type \"{prefix}\"")
    };
    let text = if value == 0 {
        format!("nil TypeID ({who}) \u{2014} UUID {uuid}")
    } else if version == 7 && variant_ok {
        let ms = (value >> 80) as u64;
        format!(
            "valid TypeID ({who}) \u{2014} UUID {uuid}, created {}",
            format_utc_ms(ms as i64)
        )
    } else {
        format!("valid TypeID shape ({who}) \u{2014} UUID {uuid} (version {version}, no embedded creation time read)")
    };
    Some(Answer {
        text,
        detail: "typeid \u{2014} the prefix (lowercase letters and inner underscores, at most 63 characters, starting and ending with a letter) names the entity type so a wrong-type id is visible in logs and can be refused by an endpoint; the 26-character suffix is the UUID in lowercase Crockford base32 with i, l, o and u left out, and its first character is at most 7 because 26 characters hold 130 bits for a 128-bit value; a version 7 UUID inside carries a 48-bit millisecond timestamp, so ids of one prefix sort by creation time as plain text, while an older UUID version encoded the same way carries no such time; there is no check digit, so a typo usually stays well-formed, and the prefix is a label anyone can write, never proof of where the id came from".to_string(),
    })
}

fn try_cuid(query: &str) -> Option<Answer> {
    let mut parts = query.split_whitespace();
    let keyword = parts.next()?;
    if !keyword.eq_ignore_ascii_case("cuid") && !keyword.eq_ignore_ascii_case("cuid1") {
        return None;
    }
    let token = parts.next()?;
    if parts.next().is_some() || !(25..=26).contains(&token.len()) {
        return None;
    }
    // `c`, then the millisecond timestamp in base 36 (eight
    // characters at today's epoch, nine later), then three
    // fixed blocks: counter, fingerprint, two random blocks.
    if !token.starts_with('c')
        || !token
            .bytes()
            .all(|b| b.is_ascii_digit() || b.is_ascii_lowercase())
    {
        return None;
    }
    let split = token.len() - 16;
    let decode = |text: &str| -> Option<u64> {
        text.bytes().try_fold(0u64, |value, b| {
            let digit = match b {
                b'0'..=b'9' => u64::from(b - b'0'),
                b'a'..=b'z' => u64::from(b - b'a') + 10,
                _ => return None,
            };
            value.checked_mul(36)?.checked_add(digit)
        })
    };
    let ms = decode(&token[1..split])?;
    let counter = decode(&token[split..split + 4])?;
    Some(Answer {
        text: format!(
            "valid CUID \u{2014} created {}, counter {counter}",
            format_utc_ms(ms as i64)
        ),
        detail: "cuid \u{2014} the letter c, then the creation time in milliseconds written in base 36 (eight characters at today's epoch, growing to nine, which is why the whole id is 25 characters now and 26 later), then a four-character counter that increments per id from one process and wraps after 36^4 values, a four-character fingerprint of the generating process and host, and two four-character random blocks; the timestamp leading means ids sort roughly by creation time as plain text, but it also means this older form leaks when and roughly where an id was made, so it is an identifier, never a secret or an unguessable token; there is no check digit, so a typo usually stays well-formed, and uppercase letters are outside the spelling".to_string(),
    })
}

fn try_push_id(query: &str) -> Option<Answer> {
    let mut parts = query.split_whitespace();
    let keyword = parts.next()?;
    if !keyword.eq_ignore_ascii_case("pushid") && !keyword.eq_ignore_ascii_case("push-id") {
        return None;
    }
    let token = parts.next()?;
    if parts.next().is_some() || token.len() != 20 {
        return None;
    }
    // Eight characters of millisecond time, then twelve of
    // randomness, in an alphabet ordered so plain text sorting
    // is chronological sorting.
    const ALPHABET: &[u8] = b"-0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ_abcdefghijklmnopqrstuvwxyz";
    let mut ms: u64 = 0;
    for (index, byte) in token.bytes().enumerate() {
        let value = ALPHABET.iter().position(|&c| c == byte)? as u64;
        if index < 8 {
            ms = ms.checked_mul(64)?.checked_add(value)?;
        }
    }
    Some(Answer {
        text: format!(
            "valid push id \u{2014} created {}",
            format_utc_ms(ms as i64)
        ),
        detail: "pushid \u{2014} twenty characters holding 120 bits: the first eight encode the creation time in milliseconds since the Unix epoch (48 bits), the last twelve are 72 bits of randomness, written in a modified base64 alphabet whose order matches plain text sorting, so ids sort chronologically as strings; several ids made in the same millisecond increment the random part instead of re-rolling it, which keeps that order; the time comes from the generating client's clock, corrected against the server only after connecting, so a skewed clock puts the id in the wrong place and the embedded time is a claim, not proof; the randomness makes ids hard to guess but they are identifiers, never secrets or access tokens; there is no check digit, so a typo usually stays well-formed, and characters outside the alphabet (including + and / from ordinary base64) are not part of the spelling".to_string(),
    })
}

fn try_cuid2(query: &str) -> Option<Answer> {
    let mut parts = query.split_whitespace();
    let keyword = parts.next()?;
    if !keyword.eq_ignore_ascii_case("cuid2") {
        return None;
    }
    let value = parts.next()?;
    if parts.next().is_some() || !(4..=32).contains(&value.len()) {
        return None;
    }
    let mut bytes = value.bytes();
    if !bytes.next()?.is_ascii_lowercase()
        || !bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    {
        return None;
    }
    // One leading letter (26 choices), then base36 characters.
    let bits = 26f64.log2() + (value.len() - 1) as f64 * 36f64.log2();
    let detail = "cuid2 \u{2014} a lowercase letter followed by base36 characters (only a-z and 0-9, no symbols), so the whole id is a usable HTML/CSS/JavaScript identifier and needs no URL escaping; unlike the older cuid form, the time, counter, host fingerprint and random salt are hashed together (SHA3) before encoding, so nothing about when or where it was made can be read back and ids do not sort by age; the default length is 24, and a shorter custom length is a deliberate trade because collisions arrive sooner; there is no check digit, so a typo stays well-formed, and the shape alone proves nothing about the randomness behind it or that the id was ever issued".to_string();
    let text = if value.len() == 24 {
        format!("valid CUID2 shape \u{2014} 24 characters, about {bits:.1} bits of keyspace, no time inside")
    } else {
        format!(
            "possible custom-length CUID2 \u{2014} {} characters, about {bits:.1} bits of keyspace, no time inside",
            value.len()
        )
    };
    Some(Answer { text, detail })
}

/// `base58 encode <text>` / `base58 decode <value>` /
/// `base58check <value>`: the 58-character alphabet that
/// drops the look-alikes 0, O, I and l, locally — checking
/// a checksummed value never means pasting it (it may be a
/// key) into a converter website. The whole input is one
/// big-endian number, so there are no blocks or padding;
/// each leading zero byte is one leading `1`. The check
/// form appends the first four bytes of the payload's
/// double SHA-256 before encoding. The payload is never
/// echoed into the answer or the detail row. Other
/// orderings of the same 58 characters exist, so a verdict
/// is for this alphabet only.
fn try_base58(query: &str) -> Option<Answer> {
    const ALPHABET: &[u8; 58] = b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";
    fn encode(bytes: &[u8]) -> String {
        let leading = bytes.iter().take_while(|&&b| b == 0).count();
        // Little-endian base-58 digits of the whole number.
        let mut digits: Vec<u8> = Vec::new();
        for &byte in &bytes[leading..] {
            let mut carry = u32::from(byte);
            for digit in &mut digits {
                carry += u32::from(*digit) * 256;
                *digit = (carry % 58) as u8;
                carry /= 58;
            }
            while carry > 0 {
                digits.push((carry % 58) as u8);
                carry /= 58;
            }
        }
        let mut out = "1".repeat(leading);
        out.extend(
            digits
                .iter()
                .rev()
                .map(|&d| char::from(ALPHABET[d as usize])),
        );
        out
    }
    fn decode(value: &str) -> Option<Vec<u8>> {
        let leading = value.bytes().take_while(|&b| b == b'1').count();
        // Little-endian bytes of the whole number.
        let mut bytes: Vec<u8> = Vec::new();
        for ch in value.bytes() {
            let mut carry = u32::try_from(ALPHABET.iter().position(|&a| a == ch)?).ok()?;
            for byte in &mut bytes {
                carry += u32::from(*byte) * 58;
                *byte = (carry % 256) as u8;
                carry /= 256;
            }
            while carry > 0 {
                bytes.push((carry % 256) as u8);
                carry /= 256;
            }
        }
        while bytes.last() == Some(&0) {
            bytes.pop();
        }
        let mut out = vec![0u8; leading];
        out.extend(bytes.iter().rev());
        Some(out)
    }
    let detail = "base58 \u{2014} 58 characters with the look-alikes 0, O, I and l left out, case matters, and no padding or block structure: the whole value is one big-endian number written in base 58, each leading zero byte spelled as one leading 1 because a number alone cannot carry it; plain base58 has no checksum, so a typo stays well-formed, while the check form appends the first four bytes of the payload's double SHA-256 before encoding, which catches a mistyped character but proves nothing about who owns the value or whether it was ever issued; encoding is not encryption, the payload is never echoed here, and some systems reorder the same 58 characters, so a verdict is for this alphabet only".to_string();
    let mut parts = query.split_whitespace();
    let keyword = parts.next()?;
    if keyword.eq_ignore_ascii_case("base58check") {
        let value = parts.next()?;
        if parts.next().is_some() || !(5..=128).contains(&value.len()) {
            return None;
        }
        if let Some(bad) = value.bytes().find(|b| !ALPHABET.contains(b)) {
            if !bad.is_ascii_alphanumeric() {
                return None;
            }
            return Some(Answer {
                text: format!(
                    "not Base58Check \u{2014} {} is not in the alphabet (0, O, I and l are left out on purpose)",
                    char::from(bad)
                ),
                detail,
            });
        }
        let decoded = decode(value)?;
        if decoded.len() < 5 {
            return None;
        }
        let (payload, checksum) = decoded.split_at(decoded.len() - 4);
        let first = super::sha256::sha256_hex(payload);
        let first_bytes: Vec<u8> = (0..32)
            .map(|i| u8::from_str_radix(&first[i * 2..i * 2 + 2], 16).unwrap_or(0))
            .collect();
        let expected = super::sha256::sha256_hex(&first_bytes);
        let matches = checksum
            .iter()
            .enumerate()
            .all(|(i, &b)| format!("{b:02x}") == expected[i * 2..i * 2 + 2]);
        let text = if matches {
            format!(
                "valid Base58Check \u{2014} {}-byte payload, first byte 0x{:02x}, checksum matches",
                payload.len(),
                payload[0]
            )
        } else {
            "checksum does not match \u{2014} a character was mistyped or changed; do not use it"
                .to_string()
        };
        return Some(Answer { text, detail });
    }
    if !keyword.eq_ignore_ascii_case("base58") {
        return None;
    }
    let verb = parts.next()?;
    if verb.eq_ignore_ascii_case("encode") {
        let rest = query.splitn(3, char::is_whitespace).nth(2)?.trim();
        if rest.is_empty() {
            return None;
        }
        return Some(Answer {
            text: encode(rest.as_bytes()),
            detail,
        });
    }
    if !verb.eq_ignore_ascii_case("decode") {
        return None;
    }
    let value = parts.next()?;
    if parts.next().is_some() || value.len() > 128 {
        return None;
    }
    let text = String::from_utf8(decode(value)?).ok()?;
    if text.is_empty() || text.chars().any(char::is_control) {
        return None;
    }
    Some(Answer { text, detail })
}

fn try_origin_agent_cluster(query: &str) -> Option<Answer> {
    let mut parts = query.split_whitespace();
    let keyword = parts.next()?;
    if !keyword.eq_ignore_ascii_case("origin-agent-cluster") {
        return None;
    }
    let value = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let detail = "origin-agent-cluster \u{2014} an agent cluster is the group of pages and workers that may share memory and synchronously reach each other; keyed by site, same-site subdomains can share one, keyed by origin only the exact scheme, host and port do; ?1 (the structured-field spelling of true) requests origin keying, which makes setting document.domain a no-op and stops WebAssembly modules being posted to same-site cross-origin pages; it is a hint, not a guarantee of a separate process, and not a security feature by itself, so it never replaces the cross-origin opener and embedder policies; send it consistently on every response from the origin, because the first response in a browsing context group decides, and check window.originAgentCluster for what was actually granted; the specification defines only the ?1 opt-in and ignores other values, while some engines now default to origin keying and honor ?0 as the opt-out that re-enables document.domain sharing, so what ?0 does depends on the engine".to_string();
    let text = match value {
        "?1" => {
            "origin-keyed agent cluster requested \u{2014} this origin alone, not the whole site"
        }
        "?0" => {
            "site-keyed agent cluster requested \u{2014} an opt-out only where the engine honors it"
        }
        _ => "not a defined value \u{2014} only ?1 requests origin keying",
    };
    Some(Answer {
        text: text.to_string(),
        detail,
    })
}

fn try_dns_prefetch_control(query: &str) -> Option<Answer> {
    let mut parts = query.split_whitespace();
    let keyword = parts.next()?;
    if !keyword.eq_ignore_ascii_case("x-dns-prefetch-control") {
        return None;
    }
    let value = parts.next()?;
    if parts.next().is_some()
        || value.len() > 32
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return None;
    }
    let detail = "x-dns-prefetch-control \u{2014} a non-standard response header (also available as a meta http-equiv in the page) controlling speculative DNS resolution: before any click, the browser may resolve the hostnames of links and referenced resources so the lookup latency is already paid when one is followed; every such query is visible to the resolver and to network observers, so on a page whose linked domains reveal something about its contents (user-generated links, a login or account page) prefetching leaks those domains to parties the user never chose to visit, which is what off prevents; engines differ on the edges: some keep prefetching off on HTTPS pages whatever on says, others use on to enable a hover-time lookup there, and explicit dns-prefetch link hints may still run under off in one engine while stopping in another, so off is a request with uneven support, never a guarantee no lookup happens; any non-empty value other than on is read as off by some engines, and once a document has turned prefetching off a later on is ignored for that document's lifetime".to_string();
    let text = if value.eq_ignore_ascii_case("on") {
        "DNS prefetching enabled \u{2014} link hostnames may resolve before any click"
    } else if value.eq_ignore_ascii_case("off") {
        "DNS prefetching disabled \u{2014} link hostnames are not resolved speculatively"
    } else {
        "not a defined value \u{2014} only on and off are defined, and anything else is read as off by some engines"
    };
    Some(Answer {
        text: text.to_string(),
        detail,
    })
}

fn try_cross_domain_policies(query: &str) -> Option<Answer> {
    let mut parts = query.split_whitespace();
    let keyword = parts.next()?;
    if !keyword.eq_ignore_ascii_case("x-permitted-cross-domain-policies") {
        return None;
    }
    let value = parts.next()?;
    if parts.next().is_some()
        || value.len() > 32
        || !value.bytes().all(|b| b.is_ascii_alphabetic() || b == b'-')
    {
        return None;
    }
    let detail = "x-permitted-cross-domain-policies \u{2014} an unofficial meta-policy header for cross-domain policy files (crossdomain.xml and its kin), which some document-reader and plugin clients still honor to decide whether data may be loaded across domain boundaries; it does nothing for ordinary web pages, where CORS is the mechanism, but a policy file added by accident or by an attacker can grant those clients cross-domain reads, which is why none is the common hardening value and scanners still check for it; the defined values are exact lowercase tokens, so a capitalized, quoted or semicolon-terminated spelling is not recognized and the client falls back to its own default, meaning a malformed none protects nothing; master-only trusts only the policy file at the site root, by-content-type only files served as text/x-cross-domain-policy over HTTP or HTTPS, by-ftp-filename only crossdomain.xml names over FTP, all trusts every policy file on the domain, and none-this-response declares this response itself is not a policy file whatever its type or location".to_string();
    let text = match value {
        "none" => "no cross-domain policy file is honored \u{2014} not even the master file",
        "master-only" => "only the master policy file at the site root is honored",
        "by-content-type" => {
            "only policy files served as text/x-cross-domain-policy are honored (HTTP/HTTPS)"
        }
        "by-ftp-filename" => "only policy files named crossdomain.xml are honored (FTP only)",
        "all" => "every policy file on this domain is honored \u{2014} the permissive setting",
        "none-this-response" => "this response is declared not to be a policy file",
        _ if [
            "none",
            "master-only",
            "by-content-type",
            "by-ftp-filename",
            "all",
            "none-this-response",
        ]
        .iter()
        .any(|v| value.eq_ignore_ascii_case(v)) =>
        {
            "not recognized \u{2014} the defined values are exact lowercase tokens, so this protects nothing"
        }
        _ => "not a defined value \u{2014} the client falls back to its own default",
    };
    Some(Answer {
        text: text.to_string(),
        detail,
    })
}

fn try_accept_ch(query: &str) -> Option<Answer> {
    let (keyword, rest) = query.split_once(char::is_whitespace)?;
    let critical = if keyword.eq_ignore_ascii_case("accept-ch") {
        false
    } else if keyword.eq_ignore_ascii_case("critical-ch") {
        true
    } else {
        return None;
    };
    let rest = rest.trim();
    if rest.is_empty() || rest.len() > 512 {
        return None;
    }
    const LOW: &[&str] = &[
        "sec-ch-ua",
        "sec-ch-ua-mobile",
        "sec-ch-ua-platform",
        "save-data",
    ];
    const HIGH: &[&str] = &[
        "sec-ch-ua-full-version-list",
        "sec-ch-ua-arch",
        "sec-ch-ua-bitness",
        "sec-ch-ua-model",
        "sec-ch-ua-form-factors",
        "sec-ch-ua-platform-version",
        "sec-ch-ua-wow64",
        "device-memory",
        "sec-ch-device-memory",
        "sec-ch-dpr",
        "sec-ch-width",
        "sec-ch-viewport-width",
        "rtt",
        "downlink",
        "ect",
        "sec-ch-prefers-color-scheme",
        "sec-ch-prefers-reduced-motion",
        "sec-ch-prefers-reduced-transparency",
        "sec-ch-prefers-contrast",
        "sec-ch-forced-colors",
    ];
    let mut seen: Vec<String> = Vec::new();
    let (mut low, mut high, mut unknown) = (0usize, 0usize, 0usize);
    for token in rest.split(',') {
        let token = token.trim();
        if token.is_empty()
            || token.len() > 48
            || !token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            || !token.as_bytes()[0].is_ascii_alphabetic()
        {
            return None;
        }
        let lower = token.to_ascii_lowercase();
        if seen.contains(&lower) {
            return None;
        }
        if LOW.contains(&lower.as_str()) {
            low += 1;
        } else if HIGH.contains(&lower.as_str()) {
            high += 1;
        } else {
            unknown += 1;
        }
        seen.push(lower);
    }
    let n = seen.len();
    let plural = if n == 1 { "" } else { "s" };
    let unknown_part = if unknown > 0 {
        format!(
            "; {unknown} not a known hint name{}",
            if unknown == 1 { "" } else { "s" }
        )
    } else {
        String::new()
    };
    let text = if critical {
        format!(
            "{n} critical client hint{plural} \u{2014} a missing one retries the navigation once; each must also be in accept-ch{unknown_part}"
        )
    } else {
        format!(
            "{n} client hint{plural} requested \u{2014} {high} high-entropy (opt-in only), {low} low-entropy (sent by default){unknown_part}"
        )
    };
    let detail = "accept-ch / critical-ch \u{2014} client hints are an opt-in replacement for passive device disclosure: low-entropy hints (brand and major version, mobile flag, platform, a data-saving preference) flow by default, while high-entropy hints (full version list, architecture, bitness, device model, form factors, platform version, device memory, display and viewport sizes, network estimates, and accessibility preferences) are sent only after the origin asks for each one by name in accept-ch, over HTTPS, and the stored opt-in is scoped to that origin; the first request still arrives without them, which is what critical-ch is for: a hint named there (it must also appear in accept-ch) that was missing from the original request makes the browser retry the navigation once with it included, at a round-trip cost, so it suits only hints that would visibly change the rendered page; hints go only to the requesting origin unless the page delegates them to an embedded origin through permissions-policy, a response that adapts on a hint should name it in vary or a cache may serve the wrong variant, and a server must still serve a complete default response to clients that send no hints at all; network values are rounded and the connection type is a coarse category, which blunts but does not remove fingerprinting, so asking for hints the page does not use is disclosure for nothing".to_string();
    Some(Answer { text, detail })
}

/// `reporting-endpoints` header on the same response.
fn try_integrity_policy(query: &str) -> Option<Answer> {
    let (keyword, rest) = query.split_once(char::is_whitespace)?;
    let report_only = if keyword.eq_ignore_ascii_case("integrity-policy") {
        false
    } else if keyword.eq_ignore_ascii_case("integrity-policy-report-only") {
        true
    } else {
        return None;
    };
    let rest = rest.trim();
    if rest.is_empty() || rest.len() > 512 {
        return None;
    }
    // Split dictionary members on commas outside the
    // parenthesized inner lists.
    let mut members: Vec<&str> = Vec::new();
    let mut depth = 0i32;
    let mut start = 0usize;
    for (i, b) in rest.bytes().enumerate() {
        match b {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth < 0 {
                    return None;
                }
            }
            b',' if depth == 0 => {
                members.push(&rest[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    if depth != 0 {
        return None;
    }
    members.push(&rest[start..]);
    let mut destinations: Vec<String> = Vec::new();
    let mut sources: Option<Vec<String>> = None;
    let mut endpoints: Vec<String> = Vec::new();
    let mut seen_keys: Vec<String> = Vec::new();
    let mut notes: Vec<String> = Vec::new();
    for member in members {
        let member = member.trim();
        let (key, value) = member.split_once('=')?;
        let key = key.trim();
        let value = value.trim();
        if key.is_empty()
            || !key
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_-.*".contains(&b))
            || seen_keys.iter().any(|seen| seen == key)
        {
            return None;
        }
        seen_keys.push(key.to_string());
        let inner = value.strip_prefix('(')?.strip_suffix(')')?;
        let mut tokens: Vec<String> = Vec::new();
        for token in inner.split_whitespace() {
            if token.len() > 64
                || !token
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_-.*".contains(&b))
                || tokens.iter().any(|seen| seen == token)
            {
                return None;
            }
            tokens.push(token.to_string());
        }
        match key {
            "blocked-destinations" => destinations = tokens,
            "sources" => sources = Some(tokens),
            "endpoints" => endpoints = tokens,
            _ => notes.push(format!("the \"{key}\" key is not defined and is ignored")),
        }
    }
    let known: Vec<&str> = destinations
        .iter()
        .map(String::as_str)
        .filter(|d| matches!(*d, "script" | "style"))
        .collect();
    for destination in &destinations {
        if !matches!(destination.as_str(), "script" | "style") {
            notes.push(format!(
                "destination \"{destination}\" is not defined and is ignored"
            ));
        }
    }
    let sources_off = sources
        .as_ref()
        .is_some_and(|list| !list.iter().any(|s| s == "inline"));
    if let Some(list) = &sources {
        for source in list {
            if source != "inline" {
                notes.push(format!(
                    "source \"{source}\" is not defined; only \"inline\" (the integrity attribute) is"
                ));
            }
        }
    }
    let subject = match known.as_slice() {
        ["script"] => "scripts",
        ["style"] => "stylesheets",
        ["script", "style"] | ["style", "script"] => "scripts and stylesheets",
        _ => "",
    };
    let text = if subject.is_empty() {
        "nothing is blocked \u{2014} no defined destination is listed".to_string()
    } else if sources_off {
        format!("policy switched off \u{2014} sources without \"inline\" leave {subject} unchecked")
    } else if report_only && endpoints.is_empty() {
        format!(
            "report only \u{2014} {subject} without integrity metadata still load, and with no endpoints named nothing is sent to a collector"
        )
    } else if report_only {
        format!(
            "report only \u{2014} {subject} without integrity metadata still load, violations reported to {}",
            endpoints
                .iter()
                .map(|name| format!("endpoint \"{name}\""))
                .collect::<Vec<_>>()
                .join(", ")
        )
    } else if endpoints.is_empty() {
        format!("{subject} without integrity metadata are blocked")
    } else {
        format!(
            "{subject} without integrity metadata are blocked \u{2014} violations reported to {}",
            endpoints
                .iter()
                .map(|name| format!("endpoint \"{name}\""))
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    let mut detail = "integrity-policy \u{2014} the policy rides on the HTML document's own response and must repeat on every page (there is no meta form and no site-wide memory); a listed request passes only with a recognized integrity hash and a cors or same-origin mode, so a classic script tag needs crossorigin even for a same-origin file, while module scripts already fetch in cors mode; inline blocks make no request and stay outside it, a passing hash is still checked against the bytes, style support is still limited so a style-only policy does nothing in most browsers, and endpoint names only deliver when a reporting-endpoints header on the same response declares them; roll out report-only first, because enforcing with one unhashed script breaks that script".to_string();
    for note in notes {
        if !detail.contains(&note) {
            detail.push_str("; ");
            detail.push_str(&note);
        }
    }
    Some(Answer { text, detail })
}

/// `timing-allow-origin *` or a comma-separated origin
/// list: who may see a cross-origin resource's detailed
/// timing, read locally so checking why timing fields
/// read as zero needs no reference website. Without a
/// match the browser zeroes the detailed fields; the
/// header is independent of CORS in both directions.
/// Named origins are counted, never echoed back.
fn try_timing_allow_origin(query: &str) -> Option<Answer> {
    let (keyword, rest) = query.split_once(char::is_whitespace)?;
    if !keyword.eq_ignore_ascii_case("timing-allow-origin") {
        return None;
    }
    let rest = rest.trim();
    if rest.is_empty() || rest.len() > 512 {
        return None;
    }
    let mut wildcard = false;
    let mut null_origin = false;
    let mut origins: Vec<String> = Vec::new();
    for entry in rest.split(',') {
        let entry = entry.trim();
        if entry.is_empty() || entry.split_whitespace().count() != 1 {
            return None;
        }
        if entry == "*" {
            if wildcard {
                return None;
            }
            wildcard = true;
            continue;
        }
        if entry == "null" {
            if null_origin {
                return None;
            }
            null_origin = true;
            continue;
        }
        // A serialized origin is scheme://host[:port] only:
        // no path, query, fragment, credentials, or
        // subdomain wildcard is defined.
        let (scheme, authority) = entry.split_once("://")?;
        if !matches!(scheme, "http" | "https") || authority.is_empty() {
            return None;
        }
        let (host, port) = if let Some(rest) = authority.strip_prefix('[') {
            let (host, tail) = rest.split_once(']')?;
            let port = if tail.is_empty() {
                None
            } else {
                Some(tail.strip_prefix(':')?)
            };
            (host, port)
        } else {
            match authority.rsplit_once(':') {
                Some((host, port)) if port.bytes().all(|b| b.is_ascii_digit()) => {
                    (host, Some(port))
                }
                _ => (authority, None),
            }
        };
        let host_ok = !host.is_empty()
            && host.len() <= 253
            && !host.starts_with(['.', '-'])
            && !host.ends_with(['.', '-'])
            && host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'%'))
            && !host.contains("..");
        if !host_ok {
            return None;
        }
        if let Some(port) = port {
            let value: u32 = port.parse().ok()?;
            if value == 0 || value > 65535 || (port.len() > 1 && port.starts_with('0')) {
                return None;
            }
        }
        let normalized = entry.to_ascii_lowercase();
        if origins.contains(&normalized) {
            return None;
        }
        origins.push(normalized);
    }
    if origins.len() > 8 {
        return None;
    }
    let mut notes: Vec<String> = Vec::new();
    if wildcard && (!origins.is_empty() || null_origin) {
        notes.push(
            "the wildcard already matches every origin, so the rest of the list adds nothing"
                .to_string(),
        );
    }
    if null_origin && !wildcard {
        notes.push(
            "\"null\" matches requesters with an opaque origin (a sandboxed frame or a local file, for example), and anyone can produce one, so it grants more widely than it looks"
                .to_string(),
        );
    }
    if origins.iter().any(|origin| origin.starts_with("http://")) {
        notes.push(
            "a plain-http origin is listed; the scheme must match the reading page exactly, so it never covers the https spelling of the same site"
                .to_string(),
        );
    }
    let text = if wildcard {
        "any origin may see this resource's detailed timing".to_string()
    } else if origins.is_empty() && null_origin {
        "only opaque-origin requesters (\"null\") may see this resource's detailed timing"
            .to_string()
    } else if origins.len() == 1 && !null_origin {
        "1 named origin may see this resource's detailed timing".to_string()
    } else if null_origin {
        format!(
            "{} named origin{} plus opaque-origin requesters (\"null\") may see this resource's detailed timing",
            origins.len(),
            if origins.len() == 1 { "" } else { "s" }
        )
    } else {
        format!(
            "{} named origins may see this resource's detailed timing",
            origins.len()
        )
    };
    let mut detail = "timing-allow-origin \u{2014} without a match, a cross-origin reader gets the detailed timing fields as zero or empty (redirect, worker, DNS, connect, TLS, request and response starts, and any server-timing entries), while a same-origin resource exposes full timing with no header at all; it is independent of CORS both ways, so passing the CORS check grants no timing and this header exposes nothing about the response itself (body, size, type and status follow CORS instead); a named origin must match the reading page exactly, scheme, host and port, with no subdomain wildcard defined, and a cached copy keeps the grant it arrived with; the wildcard suits public files, while private resources should name their readers, since detailed timing is a side channel".to_string();
    for note in notes {
        detail.push_str("; ");
        detail.push_str(&note);
    }
    Some(Answer { text, detail })
}

/// `reporting-endpoints csp-endpoint="https://…/reports"`:
/// a reporting-endpoint declaration read locally, so
/// checking where violation reports go (or why none
/// arrive) needs no reference website. Each entry is a
/// lowercase structured-fields name and a quoted URL;
/// declaring an endpoint sends nothing by itself, a
/// policy must name it, and a non-secure URL is silently
/// ignored. Endpoint addresses are never echoed back.
fn try_reporting_endpoints(query: &str) -> Option<Answer> {
    if query.len() > 1024 {
        return None;
    }
    let (keyword, rest) = query.split_once(char::is_whitespace)?;
    if !keyword.eq_ignore_ascii_case("reporting-endpoints") {
        return None;
    }
    let mut rest = rest.trim();
    if rest.is_empty() {
        return None;
    }
    let mut read: Vec<String> = Vec::new();
    let mut names: Vec<String> = Vec::new();
    let mut notes: Vec<&str> = Vec::new();
    loop {
        let (name, tail) = rest.split_once('=')?;
        let name = name.trim();
        if name.is_empty() || name.len() > 64 {
            return None;
        }
        if name.bytes().any(|b| b.is_ascii_uppercase())
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-.*".contains(&b))
        {
            return Some(Answer {
                text: format!(
                    "endpoint \"{name}\" dropped \u{2014} names must be lowercase"
                ),
                detail: "reporting-endpoints \u{2014} an endpoint name is a structured-fields key: lowercase letters, digits, underscore, hyphen, dot and star, starting with a letter or star; an uppercase name fails to parse and the endpoint is silently dropped, so reports addressed to it go nowhere".to_string(),
            });
        }
        let first = name.as_bytes()[0];
        if !(first.is_ascii_lowercase() || first == b'*')
            || !name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_-.*".contains(&b))
        {
            return None;
        }
        if names.iter().any(|seen| seen == name) {
            return None;
        }
        names.push(name.to_string());
        let tail = tail.trim_start();
        let (url, mut tail) = if let Some(quoted) = tail.strip_prefix('"') {
            let end = quoted.find('"')?;
            (&quoted[..end], &quoted[end + 1..])
        } else {
            let end = tail.find([',', ';']).unwrap_or(tail.len());
            let bare = tail[..end].trim();
            if bare.is_empty() || bare.contains(char::is_whitespace) {
                return None;
            }
            return Some(Answer {
                text: format!(
                    "endpoint \"{name}\" dropped \u{2014} its address must be quoted"
                ),
                detail: "reporting-endpoints \u{2014} each value is a quoted string, name=\"https://\u{2026}/reports\"; an unquoted address fails to parse and the endpoint is silently dropped, so reports addressed to it go nowhere, and the address itself is never echoed here".to_string(),
            });
        };
        if url.is_empty() || url.contains(char::is_whitespace) || url.contains('\\') {
            return None;
        }
        // Structured-fields parameters may follow; none are
        // defined for an endpoint, so they are ignored.
        while let Some(params) = tail.trim_start().strip_prefix(';') {
            let end = params.find(',').unwrap_or(params.len());
            if params[..end].trim().is_empty() {
                return None;
            }
            notes.push("parameters after an endpoint are undefined and ignored");
            tail = &params[end..];
        }
        let lower = url.to_ascii_lowercase();
        let role = if name == "default" {
            "the fallback for deprecation, intervention and crash reports, and for policies with no endpoint of their own"
        } else {
            "named by a policy to receive its reports"
        };
        if lower.starts_with("https://") && url.len() > 8 {
            read.push(format!(
                "endpoint \"{name}\" \u{2014} {role}, reports POSTed to its HTTPS address (not shown)"
            ));
        } else if url.starts_with('/') && !url.starts_with("//") {
            read.push(format!(
                "endpoint \"{name}\" \u{2014} {role}, resolved against this page's origin (address not shown)"
            ));
            notes.push("a relative address only counts when the page itself is HTTPS");
        } else {
            read.push(format!(
                "endpoint \"{name}\" ignored \u{2014} only a secure (HTTPS) address counts"
            ));
            notes.push(
                "a non-secure endpoint is silently ignored, so its reports vanish with no error",
            );
        }
        let tail = tail.trim_start();
        if tail.is_empty() {
            break;
        }
        rest = tail.strip_prefix(',')?.trim_start();
        if rest.is_empty() || read.len() >= 8 {
            return None;
        }
    }
    let mut detail = "reporting-endpoints \u{2014} declaring an endpoint sends nothing by itself: a policy on the same response must name it (a content-security-policy report-to directive, a cross-origin policy report-to parameter, an integrity-policy endpoints list, a permissions-policy report-to, else the default endpoint), the declaration covers only the response it rode on so it must repeat on every page that can report, and delivery is a batched POST of JSON reports on the browser's own schedule; this header replaces the older Report-To groups, with one address per name and no weighting or failover".to_string();
    for note in notes {
        if !detail.contains(note) {
            detail.push_str("; ");
            detail.push_str(note);
        }
    }
    Some(Answer {
        text: read.join("; "),
        detail,
    })
}

/// `authorization Basic <base64>` / `Bearer <redacted>` /
/// `Digest username="…", …`: a credential header read
/// locally, so checking one needs no decoder website. The
/// scheme name is case-insensitive and mandatory; Basic is
/// only base64 `username:password` (reversible, HTTPS
/// only), Bearer <redacted> authorizes whoever holds it, and a
/// Digest response is a hash over the server nonce so the
/// password itself never crosses. No credential, username,
/// nonce, uri or response value is ever echoed back.
/// `proxy-authorization` reads the same shapes, addressed
/// to a proxy after a 407 instead of to the origin.
fn try_authorization(query: &str) -> Option<Answer> {
    if query.len() > 2048 {
        return None;
    }
    let (keyword, rest) = query.split_once(char::is_whitespace)?;
    let proxy = if keyword.eq_ignore_ascii_case("authorization") {
        false
    } else if keyword.eq_ignore_ascii_case("proxy-authorization") {
        true
    } else {
        return None;
    };
    let rest = rest.trim();
    let (scheme, tail) = match rest.split_once(char::is_whitespace) {
        Some((a, b)) => (a, b.trim()),
        None => (rest, ""),
    };
    let lower = scheme.to_ascii_lowercase();
    if !matches!(lower.as_str(), "basic" | "bearer" | "digest" | "negotiate") {
        return None;
    }
    let head = if proxy {
        "proxy-authorization"
    } else {
        "authorization"
    };
    let audience = if proxy {
        "these credentials go to the proxy that answered 407, not to the origin server"
    } else {
        "these credentials go to the origin server, normally after its 401 challenge"
    };
    let make = |text: String, detail: String| {
        Answer {
        text,
        detail: format!("{head} \u{2014} {detail}; {audience}, the scheme name is case-insensitive, and no credential value is echoed here"),
    }
    };
    if tail.is_empty() {
        let name = match lower.as_str() {
            "basic" => "Basic",
            "bearer" => "Bearer",
            "digest" => "Digest",
            _ => "Negotiate",
        };
        return Some(make(
            format!("broken {name} credential \u{2014} nothing follows the scheme"),
            "the scheme alone authenticates nobody; credentials must follow it".to_string(),
        ));
    }
    // token68: one opaque blob, `=` only as trailing padding.
    let token68 = |value: &str| {
        let body = value.trim_end_matches('=');
        !body.is_empty()
            && value.len() - body.len() <= 2
            && body
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._~+/".contains(&b))
    };
    match lower.as_str() {
        "basic" => {
            if tail.split_whitespace().count() != 1 {
                return None;
            }
            // Basic is standard base64 only, never URL-safe.
            let decoded = if tail.contains(['-', '_']) {
                None
            } else {
                decode_base64(tail)
            };
            let Some(decoded) = decoded else {
                return Some(make(
                    "broken Basic credential \u{2014} not standard base64".to_string(),
                    "the value must be base64 of username:password, with no URL-safe alphabet and no wrapping".to_string(),
                ));
            };
            let Some((user, password)) = decoded.split_once(':') else {
                return Some(make(
                    "broken Basic credential \u{2014} no colon inside".to_string(),
                    "decoded, it must read username:password; the first colon splits, so a password may contain colons and a username may not".to_string(),
                ));
            };
            if user.is_empty() {
                return Some(make(
                    "broken Basic credential \u{2014} empty username".to_string(),
                    "decoded, it must read username:password with a username before the first colon".to_string(),
                ));
            }
            let empty_note = if password.is_empty() {
                ", and this one carries an empty password"
            } else {
                ""
            };
            Some(make(
                "Basic credentials \u{2014} base64 username:password, not encryption".to_string(),
                format!("anyone holding this value can decode it back to the username and password, so it belongs only over HTTPS and never in a URL or a log{empty_note}; it is resent on every request, and changing it means changing the password itself"),
            ))
        }
        "bearer" => {
            let bearer_token = token68(tail);
            if tail.split_whitespace().count() != 1 || !bearer_token {
                return None;
            }
            let jwt_shaped =
                tail.matches('.').count() == 2 && tail.split('.').all(|part| !part.is_empty());
            let shape = if jwt_shaped {
                " (JWT-shaped \u{2014} its claims are readable by anyone holding it)"
            } else {
                ""
            };
            Some(make(
                format!("Bearer <redacted> \u{2014} whoever holds it is authorized{shape}"),
                "possession alone authorizes, with no proof of who presents it, so it belongs only over HTTPS and never in a URL or a log; unlike a password it can usually expire, carry limited scope, and be revoked on its own".to_string(),
            ))
        }
        "negotiate" => {
            if tail.split_whitespace().count() != 1 || !token68(tail) {
                return None;
            }
            Some(make(
                "Negotiate credential \u{2014} integrated system sign-in, token not shown".to_string(),
                "the blob is one step of a system sign-in exchange, not a password or a reusable token".to_string(),
            ))
        }
        _ => {
            // Digest: comma-separated name=value outside quotes.
            let mut parts: Vec<&str> = Vec::new();
            let mut start = 0;
            let mut in_quotes = false;
            let mut escaped = false;
            for (i, c) in tail.char_indices() {
                match c {
                    _ if escaped => escaped = false,
                    '\\' if in_quotes => escaped = true,
                    '"' => in_quotes = !in_quotes,
                    ',' if !in_quotes => {
                        parts.push(&tail[start..i]);
                        start = i + 1;
                    }
                    _ => {}
                }
            }
            if in_quotes {
                return None;
            }
            parts.push(&tail[start..]);
            let mut params: Vec<(String, String)> = Vec::new();
            for part in parts {
                let (name, value) = part.trim().split_once('=')?;
                let name = name.trim().to_ascii_lowercase();
                let value = value.trim();
                if name.is_empty()
                    || !name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-_*".contains(&b))
                    || params.iter().any(|(n, _)| *n == name)
                {
                    return None;
                }
                let value = if value.len() >= 2 && value.starts_with('"') && value.ends_with('"') {
                    value[1..value.len() - 1]
                        .replace("\\\"", "\"")
                        .replace("\\\\", "\\")
                } else if !value.is_empty()
                    && value
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-._~+/".contains(&b))
                {
                    value.to_string()
                } else {
                    return None;
                };
                params.push((name, value));
            }
            let get = |name: &str| {
                params
                    .iter()
                    .find(|(n, _)| n == name)
                    .map(|(_, v)| v.as_str())
            };
            let known = [
                "username",
                "username*",
                "realm",
                "nonce",
                "uri",
                "response",
                "algorithm",
                "qop",
                "nc",
                "cnonce",
                "opaque",
                "userhash",
            ];
            let ignored: Vec<&str> = params
                .iter()
                .map(|(n, _)| n.as_str())
                .filter(|n| !known.contains(n))
                .collect();
            let algorithm = get("algorithm").unwrap_or("MD5");
            let (algorithm_name, response_len) = match algorithm.to_ascii_lowercase().as_str() {
                "md5" => ("MD5", 32),
                "md5-sess" => ("MD5-sess", 32),
                "sha-256" => ("SHA-256", 64),
                "sha-256-sess" => ("SHA-256-sess", 64),
                "sha-512-256" => ("SHA-512-256", 64),
                "sha-512-256-sess" => ("SHA-512-256-sess", 64),
                _ => {
                    return Some(make(
                        "broken Digest credential \u{2014} undefined algorithm".to_string(),
                        "the algorithm must be one the challenge offered (MD5, SHA-256 or SHA-512-256, each with a -sess form), and MD5 is assumed when it is absent".to_string(),
                    ));
                }
            };
            let mut missing: Vec<&str> = Vec::new();
            if get("username").is_none() && get("username*").is_none() {
                missing.push("username");
            }
            for name in ["realm", "nonce", "uri", "response"] {
                if get(name).is_none() {
                    missing.push(name);
                }
            }
            if !missing.is_empty() {
                return Some(make(
                    format!(
                        "broken Digest credential \u{2014} missing {}",
                        missing.join(", ")
                    ),
                    "a Digest answer needs username, realm, nonce, uri and response, echoing the challenge's realm, nonce and opaque unchanged".to_string(),
                ));
            }
            if get("username").is_some() && get("username*").is_some() {
                return Some(make(
                    "broken Digest credential \u{2014} username and username* together".to_string(),
                    "the extended username* form replaces username, never rides beside it, and only when userhash is false".to_string(),
                ));
            }
            if let Some(userhash) = get("userhash") {
                if !matches!(userhash, "true" | "false")
                    || (userhash == "true" && get("username*").is_some())
                {
                    return Some(make(
                        "broken Digest credential \u{2014} bad userhash".to_string(),
                        "userhash is only \"true\" or \"false\"; true means the username itself is sent hashed, and username* is then not used".to_string(),
                    ));
                }
            }
            let response = get("response").unwrap_or_default();
            if response.len() != response_len || !response.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Some(make(
                    format!(
                        "broken Digest credential \u{2014} response is not {response_len} hex digits"
                    ),
                    format!("the response is the {algorithm_name} hash in hex, proving knowledge of the password without sending it"),
                ));
            }
            let qop_note = match get("qop") {
                Some(qop @ ("auth" | "auth-int")) => {
                    let nc_ok = get("nc").is_some_and(|nc| {
                        nc.len() == 8 && nc.bytes().all(|b| b.is_ascii_hexdigit())
                    });
                    if !nc_ok || get("cnonce").is_none() {
                        return Some(make(
                            "broken Digest credential \u{2014} qop needs nc and cnonce".to_string(),
                            "with qop, nc is the eight-hex-digit count of requests under this nonce (a repeat is how a server spots a replay) and cnonce is the client's own nonce".to_string(),
                        ));
                    }
                    if qop == "auth" {
                        ", qop=auth".to_string()
                    } else {
                        ", qop=auth-int (body integrity too)".to_string()
                    }
                }
                Some(_) => {
                    return Some(make(
                        "broken Digest credential \u{2014} undefined qop".to_string(),
                        "qop must match one value from the challenge: auth, or auth-int for body integrity too".to_string(),
                    ));
                }
                None => ", no qop (legacy form)".to_string(),
            };
            let ignored_note = if ignored.is_empty() {
                String::new()
            } else {
                format!(
                    "; unrecognized parameters ({}) are ignored",
                    ignored.join(", ")
                )
            };
            let sess_note = if algorithm_name.ends_with("-sess") {
                "; the -sess form folds the server and client nonces into the password hash, so it is bound to this nonce pair"
            } else {
                ""
            };
            Some(make(
                format!(
                    "Digest response \u{2014} {algorithm_name}{qop_note}, password itself never sent"
                ),
                format!("the response hash covers the username, realm, password, nonce and request uri, so it proves the password without revealing it, though a captured exchange can still be attacked offline and HTTPS remains the real protection{sess_note}{ignored_note}"),
            ))
        }
    }
}

/// `www-authenticate Basic realm="Dev", charset="UTF-8"`: an
/// authentication challenge read locally, so checking a 401
/// needs no reference website. The scheme name is
/// case-insensitive; Basic's realm is mandatory and its
/// credentials are only base64 (never encryption, HTTPS
/// only), Bearer possession alone authorizes, Digest hashes
/// over a server nonce that is never echoed back, and an
/// unrecognized parameter is ignored by clients.
fn try_www_authenticate(query: &str) -> Option<Answer> {
    let (keyword, rest) = query.split_once(char::is_whitespace)?;
    if !keyword.eq_ignore_ascii_case("www-authenticate") {
        return None;
    }
    let rest = rest.trim();
    let (scheme, tail) = match rest.split_once(char::is_whitespace) {
        Some((a, b)) => (a, b.trim()),
        None => (rest, ""),
    };
    if scheme.is_empty()
        || !scheme
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic())
        || !scheme
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b))
    {
        return None;
    }
    let lower = scheme.to_ascii_lowercase();
    let detail_tail = "a 401 must carry at least one challenge, the scheme name is case-insensitive, several challenges can ride in one header, and unrecognized parameters are ignored";
    if tail.is_empty() {
        let text = match lower.as_str() {
            "basic" => "broken Basic challenge \u{2014} realm is mandatory".to_string(),
            "bearer" => "Bearer challenge \u{2014} send an access token".to_string(),
            "digest" => {
                "broken Digest challenge \u{2014} realm, nonce and qop are required".to_string()
            }
            "negotiate" => "Negotiate challenge \u{2014} integrated system sign-in".to_string(),
            _ => return None,
        };
        return Some(Answer {
            text,
            detail: format!("www-authenticate \u{2014} {detail_tail}"),
        });
    }
    // A lone token68 blob is the legacy form; only Negotiate
    // in the short list uses it, and it is never echoed.
    if !tail.contains(['=', ',', ' ', '\t', '"']) {
        if lower != "negotiate"
            || !tail
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._~+/=".contains(&b))
        {
            return None;
        }
        return Some(Answer {
            text: "Negotiate challenge \u{2014} integrated system sign-in, token not shown"
                .to_string(),
            detail: format!("www-authenticate \u{2014} {detail_tail}"),
        });
    }
    // Split parameters on commas outside quoted strings.
    let mut parts: Vec<&str> = Vec::new();
    let mut start = 0;
    let mut in_quotes = false;
    let mut escaped = false;
    for (i, c) in tail.char_indices() {
        match c {
            _ if escaped => escaped = false,
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            ',' if !in_quotes => {
                parts.push(&tail[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    if in_quotes {
        return None;
    }
    parts.push(&tail[start..]);
    let mut params: Vec<(String, String)> = Vec::new();
    for part in parts {
        let (name, value) = part.trim().split_once('=')?;
        let name = name.trim().to_ascii_lowercase();
        let value = value.trim();
        if name.is_empty()
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b))
            || params.iter().any(|(n, _)| *n == name)
        {
            return None;
        }
        let value = if let Some(quoted) = value.strip_prefix('"') {
            let quoted = quoted.strip_suffix('"')?;
            if quoted.contains('"') && !quoted.contains("\\\"") {
                return None;
            }
            quoted.replace("\\\"", "\"").replace("\\\\", "\\")
        } else {
            if value.is_empty()
                || value
                    .bytes()
                    .any(|b| b.is_ascii_whitespace() || b == b'"' || b == b',')
            {
                return None;
            }
            value.to_string()
        };
        if value.chars().count() > 256 {
            return None;
        }
        params.push((name, value));
    }
    let get = |name: &str| {
        params
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    };
    let realm = get("realm").filter(|r| r.chars().count() <= 64);
    if get("realm").is_some() && realm.is_none() {
        return None;
    }
    let (text, note) = match lower.as_str() {
        "basic" => {
            let Some(realm) = realm else {
                return Some(Answer {
                    text: "broken Basic challenge \u{2014} realm is mandatory".to_string(),
                    detail: format!("www-authenticate \u{2014} {detail_tail}"),
                });
            };
            if get("charset").is_some_and(|c| !c.eq_ignore_ascii_case("utf-8")) {
                return Some(Answer {
                    text: format!(
                        "Basic challenge for realm \"{realm}\" \u{2014} charset is not UTF-8, the only defined value"
                    ),
                    detail: format!("www-authenticate \u{2014} {detail_tail}"),
                });
            }
            (
                format!(
                    "Basic challenge for realm \"{realm}\" \u{2014} send username and password, base64-encoded"
                ),
                "base64 is encoding, not encryption, so Basic belongs on HTTPS only and the same value replays until the password changes; the realm names the protection space, browsers may hide it against phishing, and charset only ever means UTF-8",
            )
        }
        "bearer" => {
            let text = match get("error") {
                Some("invalid_token") => {
                    "Bearer challenge \u{2014} the token was rejected (invalid_token)".to_string()
                }
                Some("invalid_request") => {
                    "Bearer challenge \u{2014} the request itself was malformed (invalid_request)"
                        .to_string()
                }
                Some("insufficient_scope") => match get("scope") {
                    Some(scope) if scope.chars().count() <= 64 => format!(
                        "Bearer challenge \u{2014} token accepted but scope \"{scope}\" is required (insufficient_scope)"
                    ),
                    _ => "Bearer challenge \u{2014} token accepted but more scope is required (insufficient_scope)"
                        .to_string(),
                },
                Some(_) => {
                    "Bearer challenge \u{2014} undefined error value, send an access token"
                        .to_string()
                }
                None => match (realm, get("scope")) {
                    (Some(realm), _) => {
                        format!("Bearer challenge for realm \"{realm}\" \u{2014} send an access token")
                    }
                    (None, Some(scope)) if scope.chars().count() <= 64 => {
                        format!("Bearer challenge \u{2014} send an access token with scope \"{scope}\"")
                    }
                    _ => "Bearer challenge \u{2014} send an access token".to_string(),
                },
            };
            (
                text,
                "whoever holds the token is authorized, so it replays until it expires and belongs on HTTPS only; error_description is developer detail and is never shown here",
            )
        }
        "digest" => {
            let missing: Vec<&str> = ["realm", "nonce", "qop"]
                .into_iter()
                .filter(|name| get(name).is_none())
                .collect();
            if !missing.is_empty() {
                return Some(Answer {
                    text: format!(
                        "broken Digest challenge \u{2014} missing {}",
                        missing.join(", ")
                    ),
                    detail: format!("www-authenticate \u{2014} {detail_tail}"),
                });
            }
            let qop = get("qop").unwrap_or_default();
            let known: Vec<&str> = qop
                .split(',')
                .map(str::trim)
                .filter(|q| *q == "auth" || *q == "auth-int")
                .collect();
            if known.is_empty() {
                return Some(Answer {
                    text: "broken Digest challenge \u{2014} qop names no known protection"
                        .to_string(),
                    detail: format!("www-authenticate \u{2014} {detail_tail}"),
                });
            }
            let algorithm = get("algorithm").unwrap_or("MD5");
            if ![
                "MD5",
                "MD5-sess",
                "SHA-256",
                "SHA-256-sess",
                "SHA-512",
                "SHA-512-sess",
            ]
            .iter()
            .any(|a| algorithm.eq_ignore_ascii_case(a))
            {
                return Some(Answer {
                    text: "Digest challenge \u{2014} undefined algorithm, clients may refuse it"
                        .to_string(),
                    detail: format!("www-authenticate \u{2014} {detail_tail}"),
                });
            }
            let stale = match get("stale") {
                Some(v) if v.eq_ignore_ascii_case("true") => {
                    ", nonce stale so retry the same password"
                }
                Some(_) => ", credentials rejected, ask again",
                None => "",
            };
            (
                format!(
                    "Digest challenge for realm \"{}\" \u{2014} {} with qop {}{stale}",
                    realm.unwrap_or_default(),
                    algorithm.to_ascii_uppercase(),
                    known.join(" + ")
                ),
                "the password itself never crosses the wire, only a hash over the server nonce (never shown here); MD5 is the weak default when algorithm is absent, auth-int also covers the body, opaque must be returned unchanged, and Digest gives no confidentiality",
            )
        }
        "negotiate" => return None,
        _ => (
            format!("{scheme} challenge \u{2014} scheme outside the short list"),
            "the client must already know this scheme to answer it; parameters are not shown",
        ),
    };
    Some(Answer {
        text,
        detail: format!("www-authenticate \u{2014} {note}; {detail_tail}"),
    })
}

/// `coords 40.75, -73.985656`: a decimal latitude/longitude
/// pair read as degrees, minutes and seconds, locally.
/// Latitude first (the order maps and GPS print; some data
/// formats swap it, so the detail names the order), sign
/// becomes the hemisphere letter, and the magnitude splits
/// in sixties with the rounding carry normalized, so 60
/// never appears in the minutes or seconds field.
fn try_coords(query: &str) -> Option<Answer> {
    let mut parts = query.split_whitespace();
    if !parts.next()?.eq_ignore_ascii_case("coords") {
        return None;
    }
    let rest: Vec<&str> = parts.collect();
    let joined = rest.join(" ");
    let (lat_s, lon_s) = match joined.split_once(',') {
        Some((a, b)) => (a.trim(), b.trim()),
        None if rest.len() == 2 => (rest[0], rest[1]),
        None => return None,
    };
    let parse = |t: &str| -> Option<f64> {
        let body = t.strip_prefix('-').unwrap_or(t);
        let (whole, frac) = match body.split_once('.') {
            Some((w, f)) => (w, Some(f)),
            None => (body, None),
        };
        if whole.is_empty()
            || !whole.bytes().all(|b| b.is_ascii_digit())
            || (whole.len() > 1 && whole.starts_with('0'))
            || frac.is_some_and(|f| f.is_empty() || !f.bytes().all(|b| b.is_ascii_digit()))
        {
            return None;
        }
        t.parse().ok()
    };
    let lat = parse(lat_s)?;
    let lon = parse(lon_s)?;
    if !(-90.0..=90.0).contains(&lat) || !(-180.0..=180.0).contains(&lon) {
        return None;
    }
    let dms = |v: f64, pos: char, neg: char| -> String {
        // Round once, in centiseconds, so carries normalize.
        let total = (v.abs() * 360_000.0).round() as u64;
        let d = total / 360_000;
        let m = (total % 360_000) / 6_000;
        let sec = (total % 6_000) as f64 / 100.0;
        let hemi = if v < 0.0 { neg } else { pos };
        format!("{d}\u{b0} {m:02}\u{2032} {sec:05.2}\u{2033} {hemi}")
    };
    Some(Answer {
        text: format!("{}, {}", dms(lat, 'N', 'S'), dms(lon, 'E', 'W')),
        detail: "coords \u{2014} latitude first, then longitude (some data formats store the pair swapped, so check the order before pasting); the sign becomes the hemisphere letter, minutes and seconds are sixtieths, and converting notation does not change the datum or make the position more accurate than the numbers given".to_string(),
    })
}

/// `css 24px` / `css 1.5rem root 10`: one CSS length read
/// against the other fixed units, locally. A rem is the
/// root font size (16px by default, named in the row and
/// overridable), the absolute units anchor to 1in = 96px
/// (so 12pt = 16px whatever the root is), and the context
/// units stay a search: an em compounds through parents,
/// a percent needs its reference, and vw/vh need a
/// viewport — none of that is in the query. A space
/// between number and unit is not CSS and stays a search.
fn try_css(query: &str) -> Option<Answer> {
    let mut parts = query.split_whitespace();
    if !parts.next()?.eq_ignore_ascii_case("css") {
        return None;
    }
    let token = parts.next()?;
    let mut root = 16.0_f64;
    match (parts.next(), parts.next(), parts.next()) {
        (None, None, None) => {}
        (Some(word), Some(size), None) if word.eq_ignore_ascii_case("root") => {
            let size = size.strip_suffix("px").unwrap_or(size);
            root = parse_css_number(size)?;
            if !(1.0..=200.0).contains(&root) {
                return None;
            }
        }
        _ => return None,
    }
    let split = token.find(|c: char| c.is_ascii_alphabetic())?;
    let (number, unit) = token.split_at(split);
    let value = parse_css_number(number)?;
    if value.abs() > 1_000_000.0 {
        return None;
    }
    let unit = unit.to_ascii_lowercase();
    // Pixels per unit; rem rides the root, the rest are fixed.
    let per_px = match unit.as_str() {
        "px" => 1.0,
        "rem" => root,
        "pt" => 96.0 / 72.0,
        "pc" => 16.0,
        "in" => 96.0,
        "cm" => 96.0 / 2.54,
        "mm" => 96.0 / 25.4,
        "q" => 96.0 / 101.6,
        _ => return None,
    };
    let px = value * per_px;
    let text = if unit == "px" {
        format!("{}rem", format_number(px / root))
    } else {
        format!("{}px", format_number(px))
    };
    Some(Answer {
        text,
        detail: format!(
            "css {}{unit} \u{2014} {}px \u{b7} {}rem at a {}px root \u{b7} {}pt; rem follows the root font size, pt is fixed at 1/72in, and em/%/vw need page context so they are not guessed",
            format_number(value),
            format_number(px),
            format_number(px / root),
            format_number(root),
            format_number(px * 0.75),
        ),
    })
}

/// A plain CSS number: optional sign, digits with an
/// optional fraction (or a bare fraction), nothing else —
/// no exponent, no thousands separators, no trailing dot.
fn parse_css_number(text: &str) -> Option<f64> {
    let body = text.strip_prefix(['-', '+']).unwrap_or(text);
    if body.is_empty() || body.ends_with('.') {
        return None;
    }
    let mut dots = 0;
    let mut digits = 0;
    for c in body.chars() {
        match c {
            '.' => dots += 1,
            c if c.is_ascii_digit() => digits += 1,
            _ => return None,
        }
    }
    if dots > 1 || digits == 0 {
        return None;
    }
    text.parse().ok()
}

/// `key Enter` / `keycode 13`: one keyboard key read
/// the three ways a keydown event names it, locally.
/// `key` is what the press means after layout and
/// modifiers, `code` is the physical position and
/// never moves with layout, and the legacy number is
/// deprecated, layout- and browser-dependent for
/// punctuation, and blind to left/right and numpad.
/// A name outside the common table stays a search.
fn try_key(query: &str) -> Option<Answer> {
    let (keyword, rest) = query.split_once(char::is_whitespace)?;
    if !keyword.eq_ignore_ascii_case("key") && !keyword.eq_ignore_ascii_case("keycode") {
        return None;
    }
    let token = rest.trim();
    if token.is_empty() || token.contains(char::is_whitespace) {
        return None;
    }
    // (aliases, key, code, legacy number, note)
    const KEYS: &[(&[&str], &str, &str, u32, &str)] = &[
        (&["enter", "return"], "Enter", "Enter", 13, "the numpad twin is code NumpadEnter with the same key and number; location 3 tells them apart"),
        (&["escape", "esc"], "Escape", "Escape", 27, "the cancel key; some dialogs also close on it only when nothing is composing"),
        (&["tab"], "Tab", "Tab", 9, "moves focus; Shift+Tab reports the same key and code with shiftKey set"),
        (&["backspace"], "Backspace", "Backspace", 8, "deletes before the caret; it is not the Delete key"),
        (&["space", "spacebar"], " ", "Space", 32, "key is a single space character, not the word Space; the old Spacebar value is gone"),
        (&["arrowleft", "left"], "ArrowLeft", "ArrowLeft", 37, "the old Left value is gone; check the full ArrowLeft"),
        (&["arrowup", "up"], "ArrowUp", "ArrowUp", 38, "the old Up value is gone; check the full ArrowUp"),
        (&["arrowright", "right"], "ArrowRight", "ArrowRight", 39, "the old Right value is gone; check the full ArrowRight"),
        (&["arrowdown", "down"], "ArrowDown", "ArrowDown", 40, "the old Down value is gone; check the full ArrowDown"),
        (&["home"], "Home", "Home", 36, "with Num Lock off, numpad 7 reports Home too, under code Numpad7"),
        (&["end"], "End", "End", 35, "with Num Lock off, numpad 1 reports End too, under code Numpad1"),
        (&["pageup", "pgup"], "PageUp", "PageUp", 33, "with Num Lock off, numpad 9 reports PageUp too, under code Numpad9"),
        (&["pagedown", "pgdn"], "PageDown", "PageDown", 34, "with Num Lock off, numpad 3 reports PageDown too, under code Numpad3"),
        (&["insert", "ins"], "Insert", "Insert", 45, "with Num Lock off, numpad 0 reports Insert too, under code Numpad0"),
        (&["delete", "del"], "Delete", "Delete", 46, "deletes after the caret; with Num Lock off, numpad . reports Delete too"),
        (&["capslock"], "CapsLock", "CapsLock", 20, "read its state with getModifierState, not by counting presses"),
        (&["shift"], "Shift", "ShiftLeft / ShiftRight", 16, "key and the number cannot tell the sides apart; code or location 1/2 can"),
        (&["shiftleft"], "Shift", "ShiftLeft", 16, "location 1; key is Shift for both sides"),
        (&["shiftright"], "Shift", "ShiftRight", 16, "location 2; key is Shift for both sides"),
        (&["control", "ctrl"], "Control", "ControlLeft / ControlRight", 17, "key and the number cannot tell the sides apart; code or location 1/2 can"),
        (&["controlleft"], "Control", "ControlLeft", 17, "location 1; key is Control for both sides"),
        (&["controlright"], "Control", "ControlRight", 17, "location 2; key is Control for both sides"),
        (&["alt"], "Alt", "AltLeft / AltRight", 18, "the right one is AltGraph on some layouts; code tells the sides apart"),
        (&["altleft"], "Alt", "AltLeft", 18, "location 1; key is Alt for both sides on most layouts"),
        (&["altright", "altgraph"], "Alt", "AltRight", 18, "location 2; on some layouts this side reports key AltGraph"),
        (&["meta", "win", "command", "cmd"], "Meta", "MetaLeft / MetaRight", 91, "the Windows or Command key; the right side has historically reported 92 or 93, so the number is the least reliable part"),
        (&["metaleft"], "Meta", "MetaLeft", 91, "location 1"),
        (&["metaright"], "Meta", "MetaRight", 93, "location 2; historically 92 in some browsers, 93 in others"),
        (&["contextmenu", "menu"], "ContextMenu", "ContextMenu", 93, "shares the legacy number with MetaRight; code is the reliable name"),
        (&["numlock"], "NumLock", "NumLock", 144, "decides whether the numpad types digits or navigation keys"),
        (&["scrolllock"], "ScrollLock", "ScrollLock", 145, "read its state with getModifierState where the platform reports it"),
        (&["pause"], "Pause", "Pause", 19, "rarely delivered to pages; do not build a shortcut on it"),
        (&["printscreen", "prtsc"], "PrintScreen", "PrintScreen", 44, "often arrives on keyup only, if at all"),
        (&["semicolon", ";"], ";", "Semicolon", 186, "US layout unshifted; the legacy number was 59 in one browser family, punctuation numbers were never standard"),
        (&["equal", "="], "=", "Equal", 187, "US layout unshifted, Shift gives +; the legacy number was 61 in one browser family"),
        (&["minus", "-"], "-", "Minus", 189, "US layout unshifted, Shift gives _; the legacy number was 173 in one browser family"),
        (&["comma", ","], ",", "Comma", 188, "US layout unshifted, Shift gives <"),
        (&["period", "."], ".", "Period", 190, "US layout unshifted, Shift gives >; the numpad twin is NumpadDecimal"),
        (&["slash", "/"], "/", "Slash", 191, "US layout unshifted, Shift gives ?; the numpad twin is NumpadDivide"),
        (&["backslash", "\\"], "\\", "Backslash", 220, "US layout unshifted, Shift gives |; ISO boards add IntlBackslash beside the left Shift"),
        (&["bracketleft", "["], "[", "BracketLeft", 219, "US layout unshifted, Shift gives {"),
        (&["bracketright", "]"], "]", "BracketRight", 221, "US layout unshifted, Shift gives }"),
        (&["quote", "'"], "'", "Quote", 222, "US layout unshifted, Shift gives the double quote"),
        (&["backquote", "`"], "`", "Backquote", 192, "US layout unshifted, Shift gives ~; on many layouts this is a dead key and key reports Dead"),
        (&["dead"], "Dead", "varies by layout", 0, "a dead key that composes the next character; it types nothing on its own, so wait for the composed input"),
        (&["process"], "Process", "varies", 229, "an input method is composing; check isComposing and leave the press alone"),
        (&["unidentified"], "Unidentified", "often empty", 229, "the browser cannot name the key, common with virtual keyboards; fall back to the input event"),
    ];
    let answer = |key: &str, code: &str, num: u32, note: &str| {
        let shown_key = if key == " " {
            "\" \" (one space)".to_string()
        } else {
            format!("\"{key}\"")
        };
        let num_part = if num == 0 {
            "no fixed legacy number".to_string()
        } else {
            format!("legacy keyCode {num}")
        };
        Answer {
            text: format!("key {shown_key} \u{b7} code \"{code}\" \u{b7} {num_part}"),
            detail: format!("key \u{2014} {note}; key follows layout and modifiers, code names the physical position, and the legacy number is deprecated, so new code checks key or code"),
        }
    };
    let lower = token.to_ascii_lowercase();
    // A two-or-three digit token is a legacy number
    // read back; one digit is the digit key itself.
    if token.len() > 1 && token.bytes().all(|b| b.is_ascii_digit()) {
        if token.starts_with('0') {
            return None;
        }
        let num: u32 = token.parse().ok()?;
        if num == 229 {
            return Some(answer("Process", "varies", 229, "an input method is composing, or a virtual keyboard cannot name the key; check isComposing and leave the press alone"));
        }
        if (65..=90).contains(&num) {
            let letter = char::from_u32(num)?;
            return Some(answer(&letter.to_ascii_lowercase().to_string(), &format!("Key{letter}"), num, "on a US layout; the number follows the letter typed, so another layout moves it while code stays put"));
        }
        if (96..=105).contains(&num) {
            let digit = num - 96;
            return Some(answer(
                &digit.to_string(),
                &format!("Numpad{digit}"),
                num,
                "location 3; with Num Lock off the same key reports a navigation key instead",
            ));
        }
        if (112..=135).contains(&num) {
            let f = num - 111;
            return Some(answer(
                &format!("F{f}"),
                &format!("F{f}"),
                num,
                "function keys past F12 exist on some boards and may never reach the page",
            ));
        }
        let (_, key, code, _, note) = KEYS.iter().find(|e| e.3 == num)?;
        return Some(answer(key, code, num, note));
    }
    if token.len() == 1 {
        let c = token.chars().next()?;
        if c.is_ascii_alphabetic() {
            let up = c.to_ascii_uppercase();
            return Some(answer(&c.to_string(), &format!("Key{up}"), up as u32, "on a US layout; key follows the layout and Shift, code stays at this position, so letter shortcuts check key and position controls check code"));
        }
        if c.is_ascii_digit() {
            return Some(answer(&c.to_string(), &format!("Digit{c}"), c as u32, "the top-row digit; the numpad twin shares the key but is code Numpad0-9 with location 3"));
        }
    }
    if let Some(rest) = lower.strip_prefix('f') {
        if let Ok(n) = rest.parse::<u32>() {
            if (1..=24).contains(&n) && rest == n.to_string() {
                return Some(answer(
                    &format!("F{n}"),
                    &format!("F{n}"),
                    111 + n,
                    "function keys past F12 exist on some boards and may never reach the page",
                ));
            }
            return None;
        }
    }
    if let Some(rest) = lower.strip_prefix("numpad") {
        if rest.len() == 1 && rest.bytes().all(|b| b.is_ascii_digit()) {
            let digit: u32 = rest.parse().ok()?;
            return Some(answer(
                rest,
                &format!("Numpad{digit}"),
                96 + digit,
                "location 3; with Num Lock off the same key reports a navigation key instead",
            ));
        }
        let named = match rest {
            "multiply" => ("*", "NumpadMultiply", 106),
            "add" => ("+", "NumpadAdd", 107),
            "subtract" => ("-", "NumpadSubtract", 109),
            "decimal" => (".", "NumpadDecimal", 110),
            "divide" => ("/", "NumpadDivide", 111),
            "enter" => ("Enter", "NumpadEnter", 13),
            _ => return None,
        };
        return Some(answer(
            named.0,
            named.1,
            named.2,
            "location 3, the numpad twin of a main-board key",
        ));
    }
    if let Some(rest) = lower.strip_prefix("digit") {
        if rest.len() == 1 && rest.bytes().all(|b| b.is_ascii_digit()) {
            let digit: u32 = rest.parse().ok()?;
            return Some(answer(
                rest,
                &format!("Digit{digit}"),
                48 + digit,
                "the top-row digit; Shift changes key but not code",
            ));
        }
        return None;
    }
    if let Some(rest) = lower.strip_prefix("key") {
        if rest.len() == 1 && rest.bytes().all(|b| b.is_ascii_alphabetic()) {
            let up = rest.to_ascii_uppercase();
            return Some(answer(rest, &format!("Key{up}"), up.as_bytes()[0] as u32, "on a US layout; code is the position, so another layout types a different letter from this key"));
        }
        return None;
    }
    let (_, key, code, num, note) = KEYS.iter().find(|e| e.0.contains(&lower.as_str()))?;
    Some(answer(key, code, *num, note))
}

/// `glob *.rs main.rs`: does one path match one glob
/// pattern, read locally. Matching is per name part:
/// `*` and `?` and a bracket class never cross `/`, a
/// leading dot must be matched by an explicit dot (so
/// `*` skips dotfiles), and a whole-part `**` is the
/// one form that crosses folders, matching zero or
/// more parts. A class is `[abc]`, `[a-z]`, `[!0-9]`
/// (a `]` first and a `-` first or last are literal).
/// Brace lists, backslash escapes, named classes and
/// a pattern with no wildcard stay searches, as does
/// any name with a space in it.
fn try_glob(query: &str) -> Option<Answer> {
    #[derive(Clone)]
    enum Tok {
        Star,
        Any,
        Lit(char),
        Class(bool, Vec<(char, char)>),
    }
    fn parse_part(part: &str) -> Option<Vec<Tok>> {
        let chars: Vec<char> = part.chars().collect();
        let mut toks = Vec::new();
        let mut i = 0;
        while i < chars.len() {
            match chars[i] {
                '*' => {
                    if chars.get(i + 1) == Some(&'*') {
                        return None; // ** only as a whole part
                    }
                    toks.push(Tok::Star);
                    i += 1;
                }
                '?' => {
                    toks.push(Tok::Any);
                    i += 1;
                }
                '[' => {
                    let mut j = i + 1;
                    let neg = matches!(chars.get(j), Some('!') | Some('^'));
                    if neg {
                        j += 1;
                    }
                    let mut ranges = Vec::new();
                    // A `]` first is a literal member.
                    if chars.get(j) == Some(&']') {
                        ranges.push((']', ']'));
                        j += 1;
                    }
                    let mut closed = false;
                    while j < chars.len() {
                        if chars[j] == ']' {
                            closed = true;
                            break;
                        }
                        if chars[j] == '[' && chars.get(j + 1) == Some(&':') {
                            return None; // named class: not read
                        }
                        // `a-z` range; a `-` last is literal,
                        // handled because the next char is `]`.
                        if chars.get(j + 1) == Some(&'-')
                            && chars.get(j + 2).is_some_and(|c| *c != ']')
                        {
                            let (lo, hi) = (chars[j], chars[j + 2]);
                            if lo > hi {
                                return None;
                            }
                            ranges.push((lo, hi));
                            j += 3;
                        } else {
                            ranges.push((chars[j], chars[j]));
                            j += 1;
                        }
                    }
                    if !closed || ranges.is_empty() {
                        return None;
                    }
                    toks.push(Tok::Class(neg, ranges));
                    i = j + 1;
                }
                '\\' | '{' | '}' => return None,
                c => {
                    toks.push(Tok::Lit(c));
                    i += 1;
                }
            }
        }
        Some(toks)
    }
    fn part_matches(toks: &[Tok], name: &str) -> bool {
        let name: Vec<char> = name.chars().collect();
        // A leading dot must be matched explicitly.
        if name.first() == Some(&'.') && !matches!(toks.first(), Some(Tok::Lit('.'))) {
            return false;
        }
        // dp[t][n]: first t tokens match first n chars.
        let mut dp = vec![vec![false; name.len() + 1]; toks.len() + 1];
        dp[0][0] = true;
        for t in 1..=toks.len() {
            dp[t][0] = matches!(toks[t - 1], Tok::Star) && dp[t - 1][0];
            for n in 1..=name.len() {
                let c = name[n - 1];
                dp[t][n] = match &toks[t - 1] {
                    Tok::Star => dp[t - 1][n] || dp[t][n - 1],
                    Tok::Any => dp[t - 1][n - 1],
                    Tok::Lit(l) => *l == c && dp[t - 1][n - 1],
                    Tok::Class(neg, ranges) => {
                        (ranges.iter().any(|(lo, hi)| *lo <= c && c <= *hi) != *neg)
                            && dp[t - 1][n - 1]
                    }
                };
            }
        }
        dp[toks.len()][name.len()]
    }

    let mut words = query.split_whitespace();
    if !words.next()?.eq_ignore_ascii_case("glob") {
        return None;
    }
    let pattern = words.next()?;
    let path = words.next()?;
    if words.next().is_some()
        || !pattern.contains(['*', '?', '['])
        || pattern.starts_with('/')
        || pattern.ends_with('/')
        || path.starts_with('/')
        || path.ends_with('/')
        || path.contains('\\')
    {
        return None;
    }
    let pat_parts: Vec<&str> = pattern.split('/').collect();
    let path_parts: Vec<&str> = path.split('/').collect();
    if pat_parts.iter().chain(&path_parts).any(|p| p.is_empty())
        || path_parts.iter().any(|p| matches!(*p, "." | ".."))
    {
        return None;
    }
    // Parse every part up front so a malformed pattern
    // stays a search even where `**` could skip it.
    let mut parsed: Vec<Option<Vec<Tok>>> = Vec::new();
    for part in &pat_parts {
        if *part == "**" {
            parsed.push(None);
        } else {
            parsed.push(Some(parse_part(part)?));
        }
    }
    // dp[p][n]: first p pattern parts match first n path parts.
    let mut dp = vec![vec![false; path_parts.len() + 1]; pat_parts.len() + 1];
    dp[0][0] = true;
    for p in 1..=pat_parts.len() {
        for n in 0..=path_parts.len() {
            dp[p][n] = match &parsed[p - 1] {
                None => dp[p - 1][n] || (n > 0 && dp[p][n - 1]),
                Some(toks) => n > 0 && dp[p - 1][n - 1] && part_matches(toks, path_parts[n - 1]),
            };
        }
    }
    let matched = dp[pat_parts.len()][path_parts.len()];
    Some(Answer {
        text: if matched {
            "matches".to_string()
        } else {
            "does not match".to_string()
        },
        detail: format!(
            "glob {pattern} vs {path} \u{2014} * and ? stay inside one name part and never cross /, a leading dot needs an explicit dot, [a-z] and [!0-9] match one character, and a whole-part ** crosses folders"
        ),
    })
}

/// Seconds in plain units: `0 seconds`, `1 hour`,
/// `7 days`, `1 day 1 hour`. Days stay days (365 of
/// them is the usual year-long max-age), so no unit
/// here pretends a calendar.
fn plain_seconds(secs: u64) -> String {
    if secs == 0 {
        return "0 seconds".to_string();
    }
    let parts = [
        (secs / 86_400, "day"),
        ((secs % 86_400) / 3_600, "hour"),
        ((secs % 3_600) / 60, "minute"),
        (secs % 60, "second"),
    ];
    parts
        .iter()
        .filter(|(n, _)| *n > 0)
        .map(|(n, unit)| format!("{n} {unit}{}", if *n == 1 { "" } else { "s" }))
        .collect::<Vec<_>>()
        .join(" ")
}

/// `winerr 32` / `winerr ERROR_SHARING_VIOLATION` /
/// `winerr 0x80070005`: a Windows system error code read
/// locally, by number, name, hex, or the HRESULT form logs
/// print (`0x80070005` and `-2147024891` are both code 5 —
/// facility 7 wraps the plain code in the low half). The
/// table is the short list a dev meets — file, sharing,
/// elevation, timeout and the socket codes in the 10000s —
/// not the full registry; a code outside it stays a search
/// rather than an invented meaning.
fn try_winerr(query: &str) -> Option<Answer> {
    let (keyword, rest) = query.split_once(char::is_whitespace)?;
    if !keyword.eq_ignore_ascii_case("winerr") {
        return None;
    }
    let token = rest.trim();
    if token.is_empty() || token.contains(char::is_whitespace) {
        return None;
    }
    // (code, name, plain meaning, usual next step)
    const TABLE: &[(u32, &str, &str, &str)] = &[
        (
            0,
            "ERROR_SUCCESS",
            "the operation completed",
            "not a failure; a stale code read after success",
        ),
        (
            1,
            "ERROR_INVALID_FUNCTION",
            "incorrect function",
            "the call is not supported there",
        ),
        (
            2,
            "ERROR_FILE_NOT_FOUND",
            "the file was not found",
            "check the path and working directory",
        ),
        (
            3,
            "ERROR_PATH_NOT_FOUND",
            "the path was not found",
            "a folder in the path does not exist",
        ),
        (
            4,
            "ERROR_TOO_MANY_OPEN_FILES",
            "too many open files",
            "handles are leaking or the limit is hit",
        ),
        (
            5,
            "ERROR_ACCESS_DENIED",
            "access is denied",
            "permissions, a read-only file, or elevation needed",
        ),
        (
            6,
            "ERROR_INVALID_HANDLE",
            "the handle is invalid",
            "already closed, or never opened",
        ),
        (
            8,
            "ERROR_NOT_ENOUGH_MEMORY",
            "not enough memory",
            "the request or the process is too large",
        ),
        (
            11,
            "ERROR_BAD_FORMAT",
            "the program format is wrong",
            "wrong architecture, or not an executable at all",
        ),
        (
            13,
            "ERROR_INVALID_DATA",
            "the data is invalid",
            "corrupt or in a shape the reader rejects",
        ),
        (
            17,
            "ERROR_NOT_SAME_DEVICE",
            "cannot move across drives",
            "copy then delete instead of renaming",
        ),
        (
            18,
            "ERROR_NO_MORE_FILES",
            "no more files",
            "the end of a directory listing, often normal",
        ),
        (
            19,
            "ERROR_WRITE_PROTECT",
            "the media is write protected",
            "read-only media or a locked card",
        ),
        (
            21,
            "ERROR_NOT_READY",
            "the device is not ready",
            "drive empty, asleep, or disconnected",
        ),
        (
            23,
            "ERROR_CRC",
            "a data error (cyclic redundancy check)",
            "the disk or file is corrupt",
        ),
        (
            31,
            "ERROR_GEN_FAILURE",
            "a device is not functioning",
            "hardware or driver trouble",
        ),
        (
            32,
            "ERROR_SHARING_VIOLATION",
            "the file is in use by another process",
            "close the holder, or wait and retry",
        ),
        (
            33,
            "ERROR_LOCK_VIOLATION",
            "part of the file is locked by another process",
            "close the holder, or wait and retry",
        ),
        (
            38,
            "ERROR_HANDLE_EOF",
            "the end of the file was reached",
            "often normal at the end of a read",
        ),
        (
            39,
            "ERROR_HANDLE_DISK_FULL",
            "the disk is full",
            "free space, then retry",
        ),
        (
            50,
            "ERROR_NOT_SUPPORTED",
            "the request is not supported",
            "that filesystem or device cannot do it",
        ),
        (
            53,
            "ERROR_BAD_NETPATH",
            "the network path was not found",
            "the share or host is unreachable",
        ),
        (
            64,
            "ERROR_NETNAME_DELETED",
            "the network name is no longer available",
            "the connection dropped mid-use",
        ),
        (
            65,
            "ERROR_NETWORK_ACCESS_DENIED",
            "network access is denied",
            "share permissions refuse it",
        ),
        (
            67,
            "ERROR_BAD_NET_NAME",
            "the network name cannot be found",
            "check the share name",
        ),
        (
            80,
            "ERROR_FILE_EXISTS",
            "the file exists",
            "create-new refused to overwrite",
        ),
        (
            82,
            "ERROR_CANNOT_MAKE",
            "the file or directory cannot be created",
            "a reserved name, or the parent refuses",
        ),
        (
            87,
            "ERROR_INVALID_PARAMETER",
            "a parameter is incorrect",
            "an argument is out of range or malformed",
        ),
        (
            109,
            "ERROR_BROKEN_PIPE",
            "the pipe has ended",
            "the other end closed, often a dead child process",
        ),
        (
            111,
            "ERROR_BUFFER_OVERFLOW",
            "the file name is too long",
            "shorten the path or the buffer",
        ),
        (
            112,
            "ERROR_DISK_FULL",
            "there is not enough space on the disk",
            "free space, then retry",
        ),
        (
            120,
            "ERROR_CALL_NOT_IMPLEMENTED",
            "the function is not implemented here",
            "this platform or filesystem lacks it",
        ),
        (
            121,
            "ERROR_SEM_TIMEOUT",
            "the semaphore wait timed out",
            "the holder never released it",
        ),
        (
            122,
            "ERROR_INSUFFICIENT_BUFFER",
            "the buffer is too small",
            "ask for the needed size, then retry",
        ),
        (
            123,
            "ERROR_INVALID_NAME",
            "the name syntax is incorrect",
            "illegal characters, or a reserved device name",
        ),
        (
            126,
            "ERROR_MOD_NOT_FOUND",
            "the module was not found",
            "a DLL is missing or not on the search path",
        ),
        (
            127,
            "ERROR_PROC_NOT_FOUND",
            "the procedure was not found",
            "the DLL is the wrong version",
        ),
        (
            145,
            "ERROR_DIR_NOT_EMPTY",
            "the directory is not empty",
            "empty it first, or delete recursively",
        ),
        (
            161,
            "ERROR_BAD_PATHNAME",
            "the path is invalid",
            "check the spelling and separators",
        ),
        (
            170,
            "ERROR_BUSY",
            "the resource is in use",
            "wait, or close the holder",
        ),
        (
            183,
            "ERROR_ALREADY_EXISTS",
            "it already exists",
            "create-new refused to overwrite",
        ),
        (
            193,
            "ERROR_BAD_EXE_FORMAT",
            "not a valid application",
            "wrong architecture, or a corrupt executable",
        ),
        (
            203,
            "ERROR_ENVVAR_NOT_FOUND",
            "the environment variable was not found",
            "it is not set for this process",
        ),
        (
            206,
            "ERROR_FILENAME_EXCED_RANGE",
            "the file name or extension is too long",
            "shorten the path",
        ),
        (
            258,
            "WAIT_TIMEOUT",
            "the wait timed out",
            "the thing waited on never finished in time",
        ),
        (
            487,
            "ERROR_INVALID_ADDRESS",
            "an invalid address was used",
            "a bad pointer or a freed region",
        ),
        (
            740,
            "ERROR_ELEVATION_REQUIRED",
            "elevation is required",
            "run as administrator",
        ),
        (
            995,
            "ERROR_OPERATION_ABORTED",
            "the operation was aborted",
            "cancelled, or the thread is exiting",
        ),
        (
            1053,
            "ERROR_SERVICE_REQUEST_TIMEOUT",
            "the service did not respond in time",
            "it hung starting or stopping",
        ),
        (
            1060,
            "ERROR_SERVICE_DOES_NOT_EXIST",
            "the service does not exist",
            "not installed, or the name is wrong",
        ),
        (
            1223,
            "ERROR_CANCELLED",
            "the operation was cancelled by the user",
            "a prompt was dismissed",
        ),
        (
            1314,
            "ERROR_PRIVILEGE_NOT_HELD",
            "a required privilege is not held",
            "elevation or a policy grant is needed",
        ),
        (
            1460,
            "ERROR_TIMEOUT",
            "the operation timed out",
            "the other side never answered in time",
        ),
        (
            10013,
            "WSAEACCES",
            "socket access is denied",
            "a firewall, or binding a reserved port",
        ),
        (
            10035,
            "WSAEWOULDBLOCK",
            "the socket would block",
            "normal for a non-blocking socket; wait for readiness",
        ),
        (
            10048,
            "WSAEADDRINUSE",
            "the address is already in use",
            "another process holds that port",
        ),
        (
            10049,
            "WSAEADDRNOTAVAIL",
            "the address is not available here",
            "that IP is not assigned to this machine",
        ),
        (
            10050,
            "WSAENETDOWN",
            "the network is down",
            "the adapter or stack is off",
        ),
        (
            10051,
            "WSAENETUNREACH",
            "the network is unreachable",
            "no route to that network",
        ),
        (
            10053,
            "WSAECONNABORTED",
            "the connection was aborted",
            "the local stack tore it down",
        ),
        (
            10054,
            "WSAECONNRESET",
            "the connection was reset by the peer",
            "the other side closed abruptly",
        ),
        (
            10055,
            "WSAENOBUFS",
            "no buffer space is available",
            "too many open sockets",
        ),
        (
            10057,
            "WSAENOTCONN",
            "the socket is not connected",
            "connect first, or it already dropped",
        ),
        (
            10060,
            "WSAETIMEDOUT",
            "the connection timed out",
            "the host never answered",
        ),
        (
            10061,
            "WSAECONNREFUSED",
            "the connection was refused",
            "nothing is listening on that port",
        ),
        (
            10065,
            "WSAEHOSTUNREACH",
            "the host is unreachable",
            "no route to that host",
        ),
        (
            11001,
            "WSAHOST_NOT_FOUND",
            "the host was not found",
            "DNS has no such name",
        ),
        (
            11004,
            "WSANO_DATA",
            "no data of the requested type",
            "the name exists, that record does not",
        ),
    ];
    let upper = token.to_ascii_uppercase();
    let bare = upper.strip_prefix("ERROR_").unwrap_or(&upper);
    let by_name = TABLE.iter().find(|(_, name, _, _)| {
        *name == upper || name.strip_prefix("ERROR_").unwrap_or(name) == bare
    });
    let code: u32 = if let Some((code, _, _, _)) = by_name {
        *code
    } else if let Some(hex) = token
        .strip_prefix("0x")
        .or_else(|| token.strip_prefix("0X"))
    {
        if hex.is_empty() || hex.len() > 8 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let value = u32::from_str_radix(hex, 16).ok()?;
        // 0x8007xxxx is the HRESULT wrap of a plain code.
        if value >> 16 == 0x8007 {
            value & 0xffff
        } else {
            value
        }
    } else if let Some(negative) = token.strip_prefix('-') {
        if negative.is_empty()
            || !negative.bytes().all(|b| b.is_ascii_digit())
            || (negative.len() > 1 && negative.starts_with('0'))
        {
            return None;
        }
        let value = negative.parse::<i64>().ok()?;
        let bits = u32::try_from(4_294_967_296_i64 - value).ok()?;
        if bits >> 16 != 0x8007 {
            return None;
        }
        bits & 0xffff
    } else {
        if !token.bytes().all(|b| b.is_ascii_digit()) || (token.len() > 1 && token.starts_with('0'))
        {
            return None;
        }
        token.parse().ok()?
    };
    let (_, name, meaning, next) = TABLE.iter().find(|(c, _, _, _)| *c == code)?;
    Some(Answer {
        text: format!("{code} {name}"),
        detail: format!("{meaning} — {next}; the short list of codes a dev meets, read locally"),
    })
}

/// `dns MX` / `dns 15` / `dns mail`: what a DNS record
/// type holds, read locally. Setting up a domain means
/// meeting these ten types in a provider panel; the
/// answer names the value's shape and one example, with
/// the trap that bites (a CNAME cannot sit at the apex
/// or beside other records, an MX target is a host name
/// never an address or alias, the lowest MX/SRV number
/// wins). The keyword is required and the table is
/// deliberately short: a type outside it stays a search
/// rather than a guessed gloss, and nothing is looked
/// up — this reads the type, never a name.
fn try_dns(query: &str) -> Option<Answer> {
    let (keyword, rest) = query.split_once(char::is_whitespace)?;
    if !keyword.eq_ignore_ascii_case("dns") {
        return None;
    }
    let token = rest.trim();
    if token.is_empty() || token.contains(char::is_whitespace) {
        return None;
    }
    // (name, type number, purpose word, headline, value shape + trap, example)
    const TYPES: [(&str, u32, &str, &str, &str, &str); 10] = [
        ("A", 1, "ipv4", "a name's IPv4 address", "value is one IPv4 address; several A records on one name are all returned", "192.0.2.10"),
        ("NS", 2, "nameserver", "the zone's authoritative name servers", "value is a host name; the set at the registrar and in the zone must agree", "ns1.example.com"),
        ("CNAME", 5, "alias", "an alias to another name", "value is the canonical name, never an address; it cannot sit at the zone apex or beside other records on the same name", "www.example.com"),
        ("SOA", 6, "zone", "the zone's own settings", "one per zone, at its top: primary name server, contact mailbox, serial and timers; usually managed by the DNS host", "ns1.example.com hostmaster.example.com"),
        ("PTR", 12, "reverse", "the name behind an address (reverse DNS)", "value is a host name, stored under the reversed address; the address block's owner controls it", "mail.example.com"),
        ("MX", 15, "mail", "the domain's mail servers", "value is a preference number plus a host name, lowest preference first; the target is a host name, never an address or an alias", "10 mail.example.com"),
        ("TXT", 16, "text", "free text other systems read", "value is text: mail-sender policy, signing keys, and ownership proofs live here; publish one sender-policy record, merged, never two", "\"v=spf1 mx -all\""),
        ("AAAA", 28, "ipv6", "a name's IPv6 address", "value is one IPv6 address; a name can hold A and AAAA side by side", "2001:db8::10"),
        ("SRV", 33, "service", "where a named service runs", "value is priority, weight, port and target host, under a _service._protocol name; lowest priority wins", "10 60 5060 sip.example.com"),
        ("CAA", 257, "certificate", "which authorities may issue certificates", "value names an allowed certificate authority; with no CAA record, every authority may issue", "0 issue \"ca.example.net\""),
    ];
    let upper = token.to_ascii_uppercase();
    let found = TYPES
        .iter()
        .find(|t| t.0 == upper || t.2.eq_ignore_ascii_case(token))
        .or_else(|| {
            if token.len() > 1 && token.starts_with('0') {
                return None;
            }
            let n: u32 = token.parse().ok()?;
            TYPES.iter().find(|t| t.1 == n)
        })?;
    Some(Answer {
        text: format!("{} \u{2014} {}", found.0, found.3),
        detail: format!(
            "dns {} (type {}) \u{2014} {}; example: {}",
            found.0, found.1, found.4, found.5
        ),
    })
}

/// `url encode <text>` / `url decode <text>`: percent-
/// encoding for one URL component (a path segment, a query
/// key or value), answered locally instead of pasting the
/// value into a website. Keyword and verb are both
/// required. Encoding leaves only the unreserved set
/// (`A-Z a-z 0-9 - . _ ~`) bare and escapes every other
/// UTF-8 byte as uppercase `%XX`, so a space is `%20` and
/// a delimiter in the value can never split the component
/// it lands in. Decoding reverses `%XX` (either hex case)
/// and keeps `+` a literal plus: plus-as-space belongs to
/// form encoding, not to URLs, so guessing it would
/// corrupt values like `a+b`. Malformed escapes, bytes
/// that are not UTF-8 text, and control characters stay
/// a search.
fn try_url_codec(query: &str) -> Option<Answer> {
    fn next_word(s: &str) -> Option<(&str, &str)> {
        let s = s.trim_start();
        let end = s.find(char::is_whitespace).unwrap_or(s.len());
        if end == 0 {
            return None;
        }
        Some((&s[..end], &s[end..]))
    }
    let (keyword, rest) = next_word(query)?;
    if !keyword.eq_ignore_ascii_case("url") {
        return None;
    }
    let (verb, rest) = next_word(rest)?;
    let payload = rest.trim();
    if payload.is_empty() || payload.chars().any(char::is_control) {
        return None;
    }
    let text = if verb.eq_ignore_ascii_case("encode") {
        let mut out = String::with_capacity(payload.len());
        for &b in payload.as_bytes() {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
                out.push(char::from(b));
            } else {
                out.push('%');
                out.push(char::from(b"0123456789ABCDEF"[usize::from(b >> 4)]));
                out.push(char::from(b"0123456789ABCDEF"[usize::from(b & 0x0f)]));
            }
        }
        out
    } else if verb.eq_ignore_ascii_case("decode") {
        let bytes = payload.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'%' {
                let hex = |b: u8| -> Option<u8> {
                    match b {
                        b'0'..=b'9' => Some(b - b'0'),
                        b'a'..=b'f' => Some(b - b'a' + 10),
                        b'A'..=b'F' => Some(b - b'A' + 10),
                        _ => None,
                    }
                };
                out.push((hex(*bytes.get(i + 1)?)? << 4) | hex(*bytes.get(i + 2)?)?);
                i += 3;
            } else {
                out.push(bytes[i]);
                i += 1;
            }
        }
        let text = String::from_utf8(out).ok()?;
        if text.is_empty() || text.chars().any(char::is_control) {
            return None;
        }
        text
    } else {
        return None;
    };
    Some(Answer {
        text,
        detail: normalized(query),
    })
}

/// `base64 encode <text>` / `base64 decode <token>`: the
/// encoding dev tools and APIs print constantly, answered
/// locally instead of pasting the value into a website.
/// Keyword and verb are both required, so a bare token or a
/// search mentioning base64 stays a search. Encoding is the
/// standard alphabet with padding; decoding also accepts
/// the URL-safe alphabet (`-`/`_`) and missing padding, as
/// tokens in URLs commonly omit it, but never a mix of both
/// alphabets, non-canonical pad bits, or a result that is
/// not plain text (invalid UTF-8 or control characters).
fn try_base64(query: &str) -> Option<Answer> {
    fn next_word(s: &str) -> Option<(&str, &str)> {
        let s = s.trim_start();
        let end = s.find(char::is_whitespace).unwrap_or(s.len());
        if end == 0 {
            return None;
        }
        Some((&s[..end], &s[end..]))
    }
    let (keyword, rest) = next_word(query)?;
    if !keyword.eq_ignore_ascii_case("base64") {
        return None;
    }
    let (verb, rest) = next_word(rest)?;
    let payload = rest.trim();
    if payload.is_empty() {
        return None;
    }
    let text = if verb.eq_ignore_ascii_case("encode") {
        super::icons::base64_encode(payload.as_bytes())
    } else if verb.eq_ignore_ascii_case("decode") {
        decode_base64(payload)?
    } else {
        return None;
    };
    Some(Answer {
        text,
        detail: normalized(query),
    })
}

/// `base32 encode <text>` / `base32 decode <value>`: the
/// RFC 4648 alphabet (A-Z, then 2-7) both ways, locally —
/// the spelling two-factor secret keys use, so checking
/// one never means pasting it into a converter website.
/// Encoding pads with `=` to a multiple of eight; decoding
/// accepts that padding or none, either case, and the
/// space- or hyphen-grouped spelling setup screens print,
/// but nothing else: 0, 1, 8 and 9 are not in the alphabet,
/// a final group of 1, 3 or 6 characters holds no whole
/// number of bytes, and non-zero pad bits are not the
/// canonical form. The payload is never echoed into the
/// detail row, since it may be a live secret; the decoded
/// text must be plain UTF-8 with no control characters.
/// Other alphabets (hex, Crockford) stay searches.
fn try_base32(query: &str) -> Option<Answer> {
    fn next_word(s: &str) -> Option<(&str, &str)> {
        let s = s.trim_start();
        let end = s.find(char::is_whitespace).unwrap_or(s.len());
        if end == 0 {
            return None;
        }
        Some((&s[..end], &s[end..]))
    }
    const ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    fn encode(bytes: &[u8]) -> String {
        let mut out = String::with_capacity(bytes.len().div_ceil(5) * 8);
        for chunk in bytes.chunks(5) {
            let mut acc = 0u64;
            for &b in chunk {
                acc = (acc << 8) | u64::from(b);
            }
            let chars = (chunk.len() * 8).div_ceil(5);
            acc <<= chars * 5 - chunk.len() * 8;
            for i in (0..chars).rev() {
                out.push(char::from(ALPHABET[((acc >> (i * 5)) & 31) as usize]));
            }
            while !out.len().is_multiple_of(8) {
                out.push('=');
            }
        }
        out
    }
    let (keyword, rest) = next_word(query)?;
    if !keyword.eq_ignore_ascii_case("base32") {
        return None;
    }
    let (verb, rest) = next_word(rest)?;
    let payload = rest.trim();
    if payload.is_empty() {
        return None;
    }
    if verb.eq_ignore_ascii_case("encode") {
        return Some(Answer {
            text: encode(payload.as_bytes()),
            detail:
                "base32 encode \u{b7} RFC 4648 alphabet, padded \u{b7} encoding is not encryption"
                    .to_string(),
        });
    }
    if !verb.eq_ignore_ascii_case("decode") {
        return None;
    }
    // Grouping separators are presentation only.
    let compact: String = payload
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .collect();
    let pad = compact.bytes().rev().take_while(|&b| b == b'=').count();
    let body = &compact[..compact.len() - pad];
    if body.is_empty()
        || !matches!(body.len() % 8, 0 | 2 | 4 | 5 | 7)
        || (pad > 0 && (!compact.len().is_multiple_of(8) || pad != (8 - body.len() % 8) % 8))
    {
        return None;
    }
    let mut bytes = Vec::with_capacity(body.len() * 5 / 8);
    let mut acc = 0u32;
    let mut bits = 0u32;
    for b in body.bytes() {
        let value = match b {
            b'A'..=b'Z' => u32::from(b - b'A'),
            b'a'..=b'z' => u32::from(b - b'a'),
            b'2'..=b'7' => u32::from(b - b'2') + 26,
            _ => return None,
        };
        acc = (acc << 5) | value;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            bytes.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    // Canonical form: re-encoding reproduces the body, so
    // the discarded pad bits were zero.
    if encode(&bytes).trim_end_matches('=') != body.to_ascii_uppercase() {
        return None;
    }
    let text = String::from_utf8(bytes).ok()?;
    if text.is_empty() || text.chars().any(char::is_control) {
        return None;
    }
    Some(Answer {
        text,
        detail: "base32 decode \u{b7} RFC 4648 alphabet \u{b7} encoding is not encryption"
            .to_string(),
    })
}

/// `jwt decode <token>`: read a JSON Web Token's claims
/// locally instead of pasting the token into a website —
/// the header and payload are only base64url-encoded JSON,
/// so anyone holding the token can read them, and handing
/// one to a decoder site hands over a live credential.
/// Keyword and verb are both required. Exactly three
/// dot-separated segments; header and payload must each
/// decode to a JSON object, the header must name its
/// algorithm, and the signature segment must agree with it
/// (empty only for `alg: none`, present otherwise).
/// Decoding is not verifying: Pico has no key, so the
/// detail row always says the signature was not checked,
/// an unsigned token says so louder, and the token itself
/// is never echoed into the row. A numeric `exp` claim
/// also reads as its UTC date in the detail row.
fn try_jwt(query: &str) -> Option<Answer> {
    /// Longest token considered; real ones run to a few
    /// hundred characters, and anything past this is a
    /// search, not a credential to chew on.
    const MAX_TOKEN_CHARS: usize = 8192;
    fn next_word(s: &str) -> Option<(&str, &str)> {
        let s = s.trim_start();
        let end = s.find(char::is_whitespace).unwrap_or(s.len());
        if end == 0 {
            return None;
        }
        Some((&s[..end], &s[end..]))
    }
    let (keyword, rest) = next_word(query)?;
    if !keyword.eq_ignore_ascii_case("jwt") {
        return None;
    }
    let (verb, rest) = next_word(rest)?;
    if !verb.eq_ignore_ascii_case("decode") {
        return None;
    }
    let token = rest.trim();
    if token.is_empty()
        || token.chars().count() > MAX_TOKEN_CHARS
        || token.chars().any(char::is_whitespace)
    {
        return None;
    }
    let mut segments = token.split('.');
    let (header_seg, payload_seg, signature_seg) =
        (segments.next()?, segments.next()?, segments.next()?);
    if segments.next().is_some() || header_seg.is_empty() || payload_seg.is_empty() {
        return None;
    }
    // JWT segments are base64url without padding; the
    // standard alphabet and `=` padding are not token
    // shapes, and accepting them would bless lookalikes.
    let segment_ok = |seg: &str| {
        seg.len() % 4 != 1
            && seg
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    };
    if !segment_ok(header_seg) || !segment_ok(payload_seg) || !segment_ok(signature_seg) {
        return None;
    }
    let header: serde_json::Value =
        serde_json::from_slice(&decode_base64_bytes(header_seg)?).ok()?;
    let payload: serde_json::Value =
        serde_json::from_slice(&decode_base64_bytes(payload_seg)?).ok()?;
    let alg = header.get("alg")?.as_str()?;
    // The algorithm name lands in the detail row; only the
    // plain token shape real algorithm names use may pass,
    // so a crafted header cannot dress the row up.
    if alg.is_empty()
        || alg.len() > 32
        || !alg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        || !header.is_object()
        || !payload.is_object()
    {
        return None;
    }
    let unsigned = alg.eq_ignore_ascii_case("none");
    if unsigned != signature_seg.is_empty() {
        return None;
    }
    let mut detail = if unsigned {
        "jwt decode · alg none · UNSIGNED, signature not verified".to_string()
    } else {
        format!("jwt decode · alg {alg} · signature not verified")
    };
    if let Some(exp) = payload.get("exp").and_then(serde_json::Value::as_i64) {
        if let Some(when) = try_unix_timestamp(&format!("unix {exp}")) {
            detail.push_str(&format!(" · expires {}", when.text));
        }
    }
    Some(Answer {
        text: serde_json::to_string(&payload).ok()?,
        detail,
    })
}

/// `json format <value>` / `json minify <value>`: read a
/// JSON object or array locally instead of pasting a
/// payload — which may carry secrets — into a formatter
/// website. The reader is token-level on purpose: it
/// validates strictly (RFC 8259 grammar, string escapes
/// with paired surrogates, no leading zeros, no trailing
/// commas) and re-emits the original string and number
/// lexemes in the original order, so duplicate names,
/// key order and integers too big for a float survive
/// byte for byte; only insignificant whitespace changes.
/// The detail row names validity and the top-level size,
/// never the payload. Anything invalid stays a search —
/// Pico does not guess at repairs.
fn try_json(query: &str) -> Option<Answer> {
    /// Longest payload considered, like the JWT cap.
    const MAX_JSON_CHARS: usize = 8192;
    /// Deepest nesting accepted; real payloads sit far
    /// shallower, and the cap keeps the recursion bounded.
    const MAX_JSON_DEPTH: usize = 100;

    struct Reader<'a> {
        bytes: &'a [u8],
        pos: usize,
        pretty: bool,
        out: String,
    }
    impl Reader<'_> {
        fn peek(&self) -> Option<u8> {
            self.bytes.get(self.pos).copied()
        }
        fn skip_ws(&mut self) {
            while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
                self.pos += 1;
            }
        }
        fn expect(&mut self, b: u8) -> Option<()> {
            self.skip_ws();
            if self.peek() == Some(b) {
                self.pos += 1;
                Some(())
            } else {
                None
            }
        }
        fn indent(&mut self, depth: usize) {
            if self.pretty {
                self.out.push('\n');
                for _ in 0..depth {
                    self.out.push_str("  ");
                }
            }
        }
        /// One value; returns the member/element count for a
        /// container, 0 for a scalar.
        fn value(&mut self, depth: usize) -> Option<usize> {
            if depth > MAX_JSON_DEPTH {
                return None;
            }
            self.skip_ws();
            match self.peek()? {
                b'{' => self.object(depth),
                b'[' => self.array(depth),
                b'"' => {
                    self.string()?;
                    Some(0)
                }
                b't' => self.literal("true"),
                b'f' => self.literal("false"),
                b'n' => self.literal("null"),
                b'-' | b'0'..=b'9' => self.number(),
                _ => None,
            }
        }
        fn object(&mut self, depth: usize) -> Option<usize> {
            self.pos += 1; // {
            self.out.push('{');
            self.skip_ws();
            if self.peek() == Some(b'}') {
                self.pos += 1;
                self.out.push('}');
                return Some(0);
            }
            let mut count = 0usize;
            loop {
                self.skip_ws();
                if count > 0 {
                    self.out.push(',');
                }
                self.indent(depth + 1);
                self.string()?;
                self.expect(b':')?;
                self.out.push(':');
                if self.pretty {
                    self.out.push(' ');
                }
                self.value(depth + 1)?;
                count += 1;
                self.skip_ws();
                match self.peek()? {
                    b',' => self.pos += 1,
                    b'}' => {
                        self.pos += 1;
                        self.indent(depth);
                        self.out.push('}');
                        return Some(count);
                    }
                    _ => return None,
                }
            }
        }
        fn array(&mut self, depth: usize) -> Option<usize> {
            self.pos += 1; // [
            self.out.push('[');
            self.skip_ws();
            if self.peek() == Some(b']') {
                self.pos += 1;
                self.out.push(']');
                return Some(0);
            }
            let mut count = 0usize;
            loop {
                if count > 0 {
                    self.out.push(',');
                }
                self.indent(depth + 1);
                self.value(depth + 1)?;
                count += 1;
                self.skip_ws();
                match self.peek()? {
                    b',' => self.pos += 1,
                    b']' => {
                        self.pos += 1;
                        self.indent(depth);
                        self.out.push(']');
                        return Some(count);
                    }
                    _ => return None,
                }
            }
        }
        /// A string, copied lexeme-exact after validation:
        /// escapes are the RFC set, `\u` takes four hex
        /// digits, a high surrogate must pair with a low
        /// one, and control characters never appear raw.
        /// Non-ASCII bytes copy through — the input is a
        /// `&str`, so they are already valid UTF-8 and none
        /// of their bytes can look like a quote or slash.
        fn string(&mut self) -> Option<()> {
            if self.peek() != Some(b'"') {
                return None;
            }
            let start = self.pos;
            self.pos += 1;
            loop {
                match self.peek()? {
                    b'"' => {
                        self.pos += 1;
                        // Safe slice: both ends sit on ASCII
                        // quote boundaries of a &str.
                        self.out
                            .push_str(std::str::from_utf8(&self.bytes[start..self.pos]).ok()?);
                        return Some(());
                    }
                    b'\\' => {
                        self.pos += 1;
                        match self.peek()? {
                            b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => {
                                self.pos += 1;
                            }
                            b'u' => {
                                self.pos += 1;
                                let unit = self.hex4()?;
                                if (0xD800..0xDC00).contains(&unit) {
                                    // High surrogate: a low one
                                    // must follow immediately.
                                    if self.peek() != Some(b'\\') {
                                        return None;
                                    }
                                    self.pos += 1;
                                    if self.peek() != Some(b'u') {
                                        return None;
                                    }
                                    self.pos += 1;
                                    let low = self.hex4()?;
                                    if !(0xDC00..0xE000).contains(&low) {
                                        return None;
                                    }
                                } else if (0xDC00..0xE000).contains(&unit) {
                                    return None;
                                }
                            }
                            _ => return None,
                        }
                    }
                    0x00..=0x1F => return None,
                    _ => self.pos += 1,
                }
            }
        }
        fn hex4(&mut self) -> Option<u32> {
            let mut value = 0u32;
            for _ in 0..4 {
                let digit = (self.peek()? as char).to_digit(16)?;
                value = value * 16 + digit;
                self.pos += 1;
            }
            Some(value)
        }
        fn literal(&mut self, word: &str) -> Option<usize> {
            if self.bytes[self.pos..].starts_with(word.as_bytes()) {
                self.pos += word.len();
                self.out.push_str(word);
                Some(0)
            } else {
                None
            }
        }
        /// A number copied lexeme-exact: no leading zeros,
        /// fraction and exponent each need a digit, and a
        /// big integer keeps every digit.
        fn number(&mut self) -> Option<usize> {
            let start = self.pos;
            if self.peek() == Some(b'-') {
                self.pos += 1;
            }
            match self.peek()? {
                b'0' => self.pos += 1,
                b'1'..=b'9' => {
                    while matches!(self.peek(), Some(b'0'..=b'9')) {
                        self.pos += 1;
                    }
                }
                _ => return None,
            }
            if self.peek() == Some(b'.') {
                self.pos += 1;
                if !matches!(self.peek(), Some(b'0'..=b'9')) {
                    return None;
                }
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            if matches!(self.peek(), Some(b'e' | b'E')) {
                self.pos += 1;
                if matches!(self.peek(), Some(b'+' | b'-')) {
                    self.pos += 1;
                }
                if !matches!(self.peek(), Some(b'0'..=b'9')) {
                    return None;
                }
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            self.out
                .push_str(std::str::from_utf8(&self.bytes[start..self.pos]).ok()?);
            Some(0)
        }
    }

    fn next_word(s: &str) -> Option<(&str, &str)> {
        let s = s.trim_start();
        let end = s.find(char::is_whitespace).unwrap_or(s.len());
        if end == 0 {
            return None;
        }
        Some((&s[..end], &s[end..]))
    }
    let (keyword, rest) = next_word(query)?;
    if !keyword.eq_ignore_ascii_case("json") {
        return None;
    }
    let (verb, rest) = next_word(rest)?;
    let pretty = if verb.eq_ignore_ascii_case("format") || verb.eq_ignore_ascii_case("pretty") {
        true
    } else if verb.eq_ignore_ascii_case("minify") || verb.eq_ignore_ascii_case("compact") {
        false
    } else {
        return None;
    };
    let payload = rest.trim();
    if payload.is_empty() || payload.chars().count() > MAX_JSON_CHARS {
        return None;
    }
    // Payloads only: a bare scalar is not worth a row, and
    // requiring a container keeps `json format true` a
    // search like every other bare value.
    let object = match payload.as_bytes().first() {
        Some(b'{') => true,
        Some(b'[') => false,
        _ => return None,
    };
    let mut reader = Reader {
        bytes: payload.as_bytes(),
        pos: 0,
        pretty,
        out: String::with_capacity(payload.len()),
    };
    let count = reader.value(0)?;
    reader.skip_ws();
    if reader.pos != payload.len() {
        return None;
    }
    let verb_word = if pretty { "format" } else { "minify" };
    let noun = if object { "key" } else { "item" };
    let detail = if count == 1 {
        format!("json {verb_word} \u{b7} valid \u{b7} 1 {noun}")
    } else {
        format!("json {verb_word} \u{b7} valid \u{b7} {count} {noun}s")
    };
    Some(Answer {
        text: reader.out,
        detail,
    })
}

/// Strict base64 decoding for [`try_base64`]: `None` for
/// anything outside the alphabet, bad or excess padding,
/// mixed alphabets, non-zero pad bits, or bytes that are
/// not plain text.
fn decode_base64(token: &str) -> Option<String> {
    let text = String::from_utf8(decode_base64_bytes(token)?).ok()?;
    if text.is_empty() || text.chars().any(char::is_control) {
        return None;
    }
    Some(text)
}

/// The byte core of [`decode_base64`], for callers whose
/// payload is structured text that may carry whitespace
/// (a JWT header or payload is JSON). Same strictness:
/// alphabet, padding shape and canonical pad bits.
fn decode_base64_bytes(token: &str) -> Option<Vec<u8>> {
    if token.chars().any(char::is_whitespace) {
        return None;
    }
    let pad = token.bytes().rev().take_while(|&b| b == b'=').count();
    if pad > 2 || (pad > 0 && !token.len().is_multiple_of(4)) {
        return None;
    }
    let body = &token[..token.len() - pad];
    if body.len() % 4 == 1 || body.is_empty() {
        return None;
    }
    let standard = body.bytes().any(|b| b == b'+' || b == b'/');
    let url_safe = body.bytes().any(|b| b == b'-' || b == b'_');
    if standard && url_safe {
        return None;
    }
    let value = |b: u8| -> Option<u32> {
        match b {
            b'A'..=b'Z' => Some(u32::from(b - b'A')),
            b'a'..=b'z' => Some(u32::from(b - b'a') + 26),
            b'0'..=b'9' => Some(u32::from(b - b'0') + 52),
            b'+' | b'-' => Some(62),
            b'/' | b'_' => Some(63),
            _ => None,
        }
    };
    let mut sextets = Vec::with_capacity(body.len());
    for b in body.bytes() {
        sextets.push(value(b)?);
    }
    // Canonical form: the bits padding discards are zero.
    match body.len() % 4 {
        2 if sextets.last()? & 0x0f != 0 => return None,
        3 if sextets.last()? & 0x03 != 0 => return None,
        _ => {}
    }
    if pad == 1 && body.len() % 4 != 3 {
        return None;
    }
    if pad == 2 && body.len() % 4 != 2 {
        return None;
    }
    let mut bytes = Vec::with_capacity(body.len() / 4 * 3 + 3);
    for chunk in sextets.chunks(4) {
        let n = chunk.iter().fold(0u32, |acc, &v| (acc << 6) | v) << (6 * (4 - chunk.len()));
        bytes.push((n >> 16) as u8);
        if chunk.len() > 2 {
            bytes.push((n >> 8) as u8);
        }
        if chunk.len() > 3 {
            bytes.push(n as u8);
        }
    }
    Some(bytes)
}

/// `unix <seconds>` / `unix ms <milliseconds>` (alias
/// `timestamp`): `unix 1700000000` is `2023-11-14 22:13:20
/// UTC`. Seconds are the Unix convention and milliseconds
/// the JavaScript one, so the unit is spelled out instead of
/// guessed from the digit count. The keyword is required —
/// a bare number stays a search — and the answer is always
/// UTC, labelled as such, never a guessed local zone. Only
/// whole values inside years 0000..=9999 answer; anything
/// wider stays a search rather than printing a year the
/// reader cannot check.
fn try_unix_timestamp(query: &str) -> Option<Answer> {
    let lower = query.to_lowercase();
    let mut parts = lower.split_whitespace();
    let keyword = parts.next()?;
    if keyword != "unix" && keyword != "timestamp" {
        return None;
    }
    let rest: Vec<&str> = parts.collect();
    let (millis, rest) = match rest.split_first() {
        Some((&"ms", tail)) => (true, tail),
        _ => (false, rest.as_slice()),
    };
    let token = *rest.first()?;
    // Reverse direction: a strict UTC date (optional time)
    // reads back as a timestamp. Date-only is midnight UTC,
    // as in the standard date-time string format; impossible
    // dates (Feb 30, hour 24) are refused, never rolled over.
    if token.as_bytes().first().is_some_and(u8::is_ascii_digit) && token.contains('-') {
        if rest.len() > 2 {
            return None;
        }
        let mut date = token.split('-');
        let (year, month, day) = (
            date.next()?.parse::<i64>().ok()?,
            date.next()?.parse::<i64>().ok()?,
            date.next()?.parse::<i64>().ok()?,
        );
        if date.next().is_some()
            || token.len() != 10
            || !token.bytes().all(|b| b.is_ascii_digit() || b == b'-')
            || !(0..=9999).contains(&year)
            || !(1..=12).contains(&month)
        {
            return None;
        }
        let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
        let month_days = [
            31,
            if leap { 29 } else { 28 },
            31,
            30,
            31,
            30,
            31,
            31,
            30,
            31,
            30,
            31,
        ];
        if day < 1 || day > month_days[(month - 1) as usize] {
            return None;
        }
        let (hour, minute, second) = match rest.get(1) {
            None => (0, 0, 0),
            Some(time) => {
                if time.len() != 8 {
                    return None;
                }
                let mut t = time.split(':');
                let v = (
                    t.next()?.parse::<i64>().ok()?,
                    t.next()?.parse::<i64>().ok()?,
                    t.next()?.parse::<i64>().ok()?,
                );
                // Negative (or signed) components are not
                // a time: `22:-1:00` parsed and rolled
                // into a different instant instead of
                // staying a search.
                if t.next().is_some()
                    || !time.bytes().all(|b| b.is_ascii_digit() || b == b':')
                    || !(0..=23).contains(&v.0)
                    || !(0..=59).contains(&v.1)
                    || !(0..=59).contains(&v.2)
                {
                    return None;
                }
                v
            }
        };
        // Days from civil date (inverse of the era arithmetic
        // below; March-based year keeps leap day last).
        let y = if month <= 2 { year - 1 } else { year };
        let era = y.div_euclid(400);
        let year_of_era = y.rem_euclid(400);
        let month_prime = if month > 2 { month - 3 } else { month + 9 };
        let day_of_year = (153 * month_prime + 2) / 5 + day - 1;
        let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
        let days = era * 146_097 + day_of_era - 719_468;
        let seconds = days * 86_400 + hour * 3600 + minute * 60 + second;
        let value = if millis { seconds * 1000 } else { seconds };
        return Some(Answer {
            text: value.to_string(),
            detail: format!(
                "unix {}{token}{}",
                if millis { "ms " } else { "" },
                rest.get(1).map(|t| format!(" {t}")).unwrap_or_default()
            ),
        });
    }
    if rest.len() != 1 {
        return None;
    }
    // One signed whole number; grouping marks only between
    // digits, as in the base conversion.
    let digits = token.strip_prefix(['-', '+']).unwrap_or(token);
    if digits.is_empty()
        || !digits
            .bytes()
            .all(|b| b.is_ascii_digit() || b == b'_' || b == b',')
        || digits.starts_with(['_', ','])
        || digits.ends_with(['_', ','])
        || digits.contains("__")
        || digits.contains(",,")
        || digits.contains("_,")
        || digits.contains(",_")
    {
        return None;
    }
    let cleaned: String = token.chars().filter(|c| *c != '_' && *c != ',').collect();
    let value: i64 = cleaned.parse().ok()?;
    let (seconds, ms_part) = if millis {
        (value.div_euclid(1000), value.rem_euclid(1000))
    } else {
        (value, 0)
    };
    // 0000-01-01 00:00:00 ..= 9999-12-31 23:59:59 UTC.
    if !(-62_167_219_200..=253_402_300_799).contains(&seconds) {
        return None;
    }
    let days = seconds.div_euclid(86_400);
    let day_seconds = seconds.rem_euclid(86_400);
    // Civil date from days since 1970-01-01 (the standard
    // era arithmetic; Euclidean division keeps pre-epoch
    // dates exact).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let mut year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    };
    if month <= 2 {
        year += 1;
    }
    let (hour, minute, second) = (
        day_seconds / 3600,
        (day_seconds % 3600) / 60,
        day_seconds % 60,
    );
    let fraction = if millis {
        format!(".{ms_part:03}")
    } else {
        String::new()
    };
    Some(Answer {
        text: format!(
            "{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}{fraction} UTC"
        ),
        detail: format!("unix {}{value}", if millis { "ms " } else { "" }),
    })
}

/// `<color> in|to hex|rgb|hsl`: `#ff8800 in rgb` is
/// `rgb(255, 136, 0)`, `hsl(210, 50%, 40%) in hex` is
/// `#336699`. Sources are the CSS shapes a dev pastes: `#rgb`,
/// `#rgba`, `#rrggbb`, `#rrggbbaa`, `rgb()`/`rgba()` and
/// `hsl()`/`hsla()` in comma or space form, alpha after `/` or
/// as a fourth comma value. Alpha rides through every target.
/// Channels outside their range answer `None` instead of being
/// clamped the way CSS would clamp them — a typo should stay a
/// search, not become a different color. Hue wraps, as in CSS.
fn try_color_conversion(query: &str) -> Option<Answer> {
    #[derive(Clone, Copy)]
    struct Rgba {
        r: u8,
        g: u8,
        b: u8,
        a: f64,
    }

    /// A plain decimal token only: no `inf`, `nan` or exponent
    /// spellings sneaking through the float parser.
    fn number(token: &str) -> Option<f64> {
        if token.is_empty()
            || !token
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'.' | b'-' | b'+'))
        {
            return None;
        }
        token.parse::<f64>().ok().filter(|v| v.is_finite())
    }

    fn alpha_of(token: &str) -> Option<f64> {
        let value = match token.strip_suffix('%') {
            Some(pct) => number(pct)? / 100.0,
            None => number(token)?,
        };
        (0.0..=1.0).contains(&value).then_some(value)
    }

    fn parse_hex(source: &str) -> Option<Rgba> {
        let digits = source.strip_prefix('#')?;
        if !matches!(digits.len(), 3 | 4 | 6 | 8) || !digits.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return None;
        }
        let byte = |at: usize| u8::from_str_radix(&digits[at..at + 2], 16).ok();
        let nibble = |at: usize| {
            let v = u8::from_str_radix(&digits[at..at + 1], 16).ok()?;
            Some(v * 17)
        };
        let (r, g, b, a) = if digits.len() <= 4 {
            (
                nibble(0)?,
                nibble(1)?,
                nibble(2)?,
                if digits.len() == 4 {
                    f64::from(nibble(3)?) / 255.0
                } else {
                    1.0
                },
            )
        } else {
            (
                byte(0)?,
                byte(2)?,
                byte(4)?,
                if digits.len() == 8 {
                    f64::from(byte(6)?) / 255.0
                } else {
                    1.0
                },
            )
        };
        Some(Rgba { r, g, b, a })
    }

    fn parse_function(source: &str) -> Option<Rgba> {
        let inner = source.strip_suffix(')')?;
        let (name, args) = inner.split_once('(')?;
        if !matches!(name, "rgb" | "rgba" | "hsl" | "hsla") {
            return None;
        }
        // Comma and space forms tokenize the same once commas
        // are blanked; `/` keeps its own token for the alpha.
        let spaced = args.replace(',', " ").replace('/', " / ");
        let tokens: Vec<&str> = spaced.split_whitespace().collect();
        let (channels, alpha) = match tokens.iter().position(|t| *t == "/") {
            Some(at) => {
                if tokens.len() != at + 2 {
                    return None;
                }
                (&tokens[..at], alpha_of(tokens[at + 1])?)
            }
            None if tokens.len() == 4 => (&tokens[..3], alpha_of(tokens[3])?),
            None => (tokens.as_slice(), 1.0),
        };
        if channels.len() != 3 {
            return None;
        }
        if name.starts_with("rgb") {
            let channel = |token: &str| -> Option<u8> {
                let value = match token.strip_suffix('%') {
                    Some(pct) => number(pct)? * 255.0 / 100.0,
                    None => number(token)?,
                };
                (0.0..=255.0)
                    .contains(&value)
                    .then_some(value.round() as u8)
            };
            return Some(Rgba {
                r: channel(channels[0])?,
                g: channel(channels[1])?,
                b: channel(channels[2])?,
                a: alpha,
            });
        }
        let hue = number(channels[0].strip_suffix("deg").unwrap_or(channels[0]))?.rem_euclid(360.0);
        let percent = |token: &str| -> Option<f64> {
            let value = number(token.strip_suffix('%')?)?;
            (0.0..=100.0).contains(&value).then_some(value / 100.0)
        };
        let (sat, light) = (percent(channels[1])?, percent(channels[2])?);
        let chroma = (1.0 - (2.0 * light - 1.0).abs()) * sat;
        let x = chroma * (1.0 - ((hue / 60.0) % 2.0 - 1.0).abs());
        let m = light - chroma / 2.0;
        let (r, g, b) = match hue {
            h if h < 60.0 => (chroma, x, 0.0),
            h if h < 120.0 => (x, chroma, 0.0),
            h if h < 180.0 => (0.0, chroma, x),
            h if h < 240.0 => (0.0, x, chroma),
            h if h < 300.0 => (x, 0.0, chroma),
            _ => (chroma, 0.0, x),
        };
        let byte = |v: f64| ((v + m) * 255.0).round() as u8;
        Some(Rgba {
            r: byte(r),
            g: byte(g),
            b: byte(b),
            a: alpha,
        })
    }

    fn trim_decimal(value: f64, places: usize) -> String {
        let raw = format!("{value:.places$}");
        raw.trim_end_matches('0').trim_end_matches('.').to_string()
    }

    fn render(color: Rgba, target: &str) -> String {
        // Opaque is the exact value, never the rounded
        // spelling: alpha 0.999 trimmed to two places
        // read "1" and the alpha was dropped whole.
        // The spelling widens until it stops claiming
        // an endpoint the value does not sit on.
        let mut alpha = trim_decimal(color.a, 2);
        for places in 3..=12 {
            if (alpha != "1" || color.a >= 1.0) && (alpha != "0" || color.a <= 0.0) {
                break;
            }
            alpha = trim_decimal(color.a, places);
        }
        let opaque = color.a >= 1.0;
        match target {
            "hex" => {
                if opaque {
                    format!("#{:02x}{:02x}{:02x}", color.r, color.g, color.b)
                } else {
                    format!(
                        "#{:02x}{:02x}{:02x}{:02x}",
                        color.r,
                        color.g,
                        color.b,
                        (color.a * 255.0).round() as u8
                    )
                }
            }
            "rgb" => {
                if opaque {
                    format!("rgb({}, {}, {})", color.r, color.g, color.b)
                } else {
                    format!("rgba({}, {}, {}, {alpha})", color.r, color.g, color.b)
                }
            }
            _ => {
                let (r, g, b) = (
                    f64::from(color.r) / 255.0,
                    f64::from(color.g) / 255.0,
                    f64::from(color.b) / 255.0,
                );
                let max = r.max(g).max(b);
                let min = r.min(g).min(b);
                let light = (max + min) / 2.0;
                let delta = max - min;
                let (hue, sat) = if delta == 0.0 {
                    (0.0, 0.0)
                } else {
                    let hue = if max == r {
                        60.0 * (((g - b) / delta) % 6.0)
                    } else if max == g {
                        60.0 * ((b - r) / delta + 2.0)
                    } else {
                        60.0 * ((r - g) / delta + 4.0)
                    }
                    .rem_euclid(360.0);
                    let sat = delta / (1.0 - (2.0 * light - 1.0).abs());
                    (hue, sat)
                };
                let hue = trim_decimal(if hue >= 359.95 { 0.0 } else { hue }, 1);
                let sat = trim_decimal(sat * 100.0, 1);
                let light = trim_decimal(light * 100.0, 1);
                if opaque {
                    format!("hsl({hue}, {sat}%, {light}%)")
                } else {
                    format!("hsla({hue}, {sat}%, {light}%, {alpha})")
                }
            }
        }
    }

    // The target is the last word and the separator the one
    // before it; everything ahead of them is the color, spaces
    // inside `rgb(255, 136, 0)` included.
    let lower = normalized(&query.to_lowercase());
    let mut tail = lower.rsplitn(3, ' ');
    let target = tail.next()?;
    if !matches!(target, "hex" | "rgb" | "hsl") {
        return None;
    }
    let separator = tail.next()?;
    if separator != "in" && separator != "to" {
        return None;
    }
    let source = tail.next()?.trim();
    let color = parse_hex(source).or_else(|| parse_function(source))?;
    Some(Answer {
        text: render(color, target),
        detail: normalized(query),
    })
}

// ----------------------------------------------------------------
// Unit conversion: `<number> <unit> in|to <unit>`, case-insensitive,
// with the number allowed to touch its unit (`5ft in m`).
// ----------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum Category {
    Length,
    Mass,
    Temperature,
    Data,
    DataRate,
    Time,
    Speed,
    Volume,
}

struct Unit {
    /// Canonical symbol shown in the answer, e.g. `km`, `°C`.
    symbol: &'static str,
    category: Category,
    /// Multiplier into the category base unit (metre, kilogram,
    /// byte, byte/second, second, metre/second, litre). Temperature is
    /// affine and handled separately; its factor is unused.
    to_base: f64,
}

const UNITS: &[Unit] = &[
    // Length, base metre.
    Unit {
        symbol: "mm",
        category: Category::Length,
        to_base: 0.001,
    },
    Unit {
        symbol: "cm",
        category: Category::Length,
        to_base: 0.01,
    },
    Unit {
        symbol: "m",
        category: Category::Length,
        to_base: 1.0,
    },
    Unit {
        symbol: "km",
        category: Category::Length,
        to_base: 1000.0,
    },
    Unit {
        symbol: "in",
        category: Category::Length,
        to_base: 0.0254,
    },
    Unit {
        symbol: "ft",
        category: Category::Length,
        to_base: 0.3048,
    },
    Unit {
        symbol: "yd",
        category: Category::Length,
        to_base: 0.9144,
    },
    Unit {
        symbol: "mi",
        category: Category::Length,
        to_base: 1609.344,
    },
    // Mass, base kilogram.
    Unit {
        symbol: "mg",
        category: Category::Mass,
        to_base: 0.000001,
    },
    Unit {
        symbol: "g",
        category: Category::Mass,
        to_base: 0.001,
    },
    Unit {
        symbol: "kg",
        category: Category::Mass,
        to_base: 1.0,
    },
    Unit {
        symbol: "t",
        category: Category::Mass,
        to_base: 1000.0,
    },
    Unit {
        symbol: "ton",
        category: Category::Mass,
        to_base: 907.18474,
    },
    Unit {
        symbol: "oz",
        category: Category::Mass,
        to_base: 0.028349523125,
    },
    Unit {
        symbol: "lb",
        category: Category::Mass,
        to_base: 0.45359237,
    },
    Unit {
        symbol: "stone",
        category: Category::Mass,
        to_base: 6.35029318,
    },
    // Temperature, base Celsius (affine, see below).
    Unit {
        symbol: "°C",
        category: Category::Temperature,
        to_base: 1.0,
    },
    Unit {
        symbol: "°F",
        category: Category::Temperature,
        to_base: 1.0,
    },
    Unit {
        symbol: "K",
        category: Category::Temperature,
        to_base: 1.0,
    },
    // Data, base byte. Decimal and binary prefixes are distinct
    // units, per the module note.
    Unit {
        symbol: "bit",
        category: Category::Data,
        to_base: 0.125,
    },
    Unit {
        symbol: "B",
        category: Category::Data,
        to_base: 1.0,
    },
    Unit {
        symbol: "KB",
        category: Category::Data,
        to_base: 1e3,
    },
    Unit {
        symbol: "MB",
        category: Category::Data,
        to_base: 1e6,
    },
    Unit {
        symbol: "GB",
        category: Category::Data,
        to_base: 1e9,
    },
    Unit {
        symbol: "TB",
        category: Category::Data,
        to_base: 1e12,
    },
    Unit {
        symbol: "PB",
        category: Category::Data,
        to_base: 1e15,
    },
    Unit {
        symbol: "KiB",
        category: Category::Data,
        to_base: 1024.0,
    },
    Unit {
        symbol: "MiB",
        category: Category::Data,
        to_base: 1048576.0,
    },
    Unit {
        symbol: "GiB",
        category: Category::Data,
        to_base: 1073741824.0,
    },
    Unit {
        symbol: "TiB",
        category: Category::Data,
        to_base: 1099511627776.0,
    },
    Unit {
        symbol: "PiB",
        category: Category::Data,
        to_base: 1125899906842624.0,
    },
    Unit {
        symbol: "kbit",
        category: Category::Data,
        to_base: 125.0,
    },
    Unit {
        symbol: "Mbit",
        category: Category::Data,
        to_base: 125000.0,
    },
    Unit {
        symbol: "Gbit",
        category: Category::Data,
        to_base: 125000000.0,
    },
    // Data rates, base byte/second. Bit rates use decimal
    // prefixes, as connections are sold; byte rates mirror the
    // data units above, binary prefixes included.
    Unit {
        symbol: "bit/s",
        category: Category::DataRate,
        to_base: 0.125,
    },
    Unit {
        symbol: "kbit/s",
        category: Category::DataRate,
        to_base: 125.0,
    },
    Unit {
        symbol: "Mbit/s",
        category: Category::DataRate,
        to_base: 125000.0,
    },
    Unit {
        symbol: "Gbit/s",
        category: Category::DataRate,
        to_base: 125000000.0,
    },
    Unit {
        symbol: "Tbit/s",
        category: Category::DataRate,
        to_base: 125000000000.0,
    },
    Unit {
        symbol: "B/s",
        category: Category::DataRate,
        to_base: 1.0,
    },
    Unit {
        symbol: "KB/s",
        category: Category::DataRate,
        to_base: 1e3,
    },
    Unit {
        symbol: "MB/s",
        category: Category::DataRate,
        to_base: 1e6,
    },
    Unit {
        symbol: "GB/s",
        category: Category::DataRate,
        to_base: 1e9,
    },
    Unit {
        symbol: "TB/s",
        category: Category::DataRate,
        to_base: 1e12,
    },
    Unit {
        symbol: "KiB/s",
        category: Category::DataRate,
        to_base: 1024.0,
    },
    Unit {
        symbol: "MiB/s",
        category: Category::DataRate,
        to_base: 1048576.0,
    },
    Unit {
        symbol: "GiB/s",
        category: Category::DataRate,
        to_base: 1073741824.0,
    },
    // Time, base second.
    Unit {
        symbol: "µs",
        category: Category::Time,
        to_base: 1e-6,
    },
    Unit {
        symbol: "ns",
        category: Category::Time,
        to_base: 1e-9,
    },
    Unit {
        symbol: "ms",
        category: Category::Time,
        to_base: 0.001,
    },
    Unit {
        symbol: "s",
        category: Category::Time,
        to_base: 1.0,
    },
    Unit {
        symbol: "min",
        category: Category::Time,
        to_base: 60.0,
    },
    Unit {
        symbol: "h",
        category: Category::Time,
        to_base: 3600.0,
    },
    Unit {
        symbol: "d",
        category: Category::Time,
        to_base: 86400.0,
    },
    Unit {
        symbol: "wk",
        category: Category::Time,
        to_base: 604800.0,
    },
    // Speed, base metre/second.
    Unit {
        symbol: "m/s",
        category: Category::Speed,
        to_base: 1.0,
    },
    Unit {
        symbol: "km/h",
        category: Category::Speed,
        to_base: 1000.0 / 3600.0,
    },
    Unit {
        symbol: "mph",
        category: Category::Speed,
        to_base: 0.44704,
    },
    Unit {
        symbol: "kn",
        category: Category::Speed,
        to_base: 1852.0 / 3600.0,
    },
    Unit {
        symbol: "ft/s",
        category: Category::Speed,
        to_base: 0.3048,
    },
    // Volume, base litre.
    Unit {
        symbol: "ml",
        category: Category::Volume,
        to_base: 0.001,
    },
    Unit {
        symbol: "cl",
        category: Category::Volume,
        to_base: 0.01,
    },
    Unit {
        symbol: "L",
        category: Category::Volume,
        to_base: 1.0,
    },
    Unit {
        symbol: "gal",
        category: Category::Volume,
        to_base: 3.785411784,
    },
    Unit {
        symbol: "fl oz",
        category: Category::Volume,
        to_base: 0.0295735295625,
    },
];

/// Lowercase alias to canonical symbol. Matching tries the
/// longest alias first, so `min` wins over `m` and `inches`
/// over `in`.
const ALIASES: &[(&str, &str)] = &[
    ("mm", "mm"),
    ("millimeter", "mm"),
    ("millimeters", "mm"),
    ("millimetre", "mm"),
    ("millimetres", "mm"),
    ("cm", "cm"),
    ("centimeter", "cm"),
    ("centimeters", "cm"),
    ("centimetre", "cm"),
    ("centimetres", "cm"),
    ("m", "m"),
    ("meter", "m"),
    ("meters", "m"),
    ("metre", "m"),
    ("metres", "m"),
    ("km", "km"),
    ("kilometer", "km"),
    ("kilometers", "km"),
    ("kilometre", "km"),
    ("kilometres", "km"),
    ("in", "in"),
    ("inch", "in"),
    ("inches", "in"),
    ("ft", "ft"),
    ("foot", "ft"),
    ("feet", "ft"),
    ("yd", "yd"),
    ("yard", "yd"),
    ("yards", "yd"),
    ("mi", "mi"),
    ("mile", "mi"),
    ("miles", "mi"),
    ("mg", "mg"),
    ("milligram", "mg"),
    ("milligrams", "mg"),
    ("g", "g"),
    ("gram", "g"),
    ("grams", "g"),
    ("kg", "kg"),
    ("kilogram", "kg"),
    ("kilograms", "kg"),
    ("t", "t"),
    ("tonne", "t"),
    ("tonnes", "t"),
    ("metric ton", "t"),
    ("metric tons", "t"),
    ("ton", "ton"),
    ("tons", "ton"),
    ("oz", "oz"),
    ("ounce", "oz"),
    ("ounces", "oz"),
    ("lb", "lb"),
    ("lbs", "lb"),
    ("pound", "lb"),
    ("pounds", "lb"),
    ("stone", "stone"),
    ("stones", "stone"),
    ("c", "°C"),
    ("celsius", "°C"),
    ("centigrade", "°C"),
    ("f", "°F"),
    ("fahrenheit", "°F"),
    ("k", "K"),
    ("kelvin", "K"),
    ("kelvins", "K"),
    ("bit", "bit"),
    ("bits", "bit"),
    ("b", "B"),
    ("byte", "B"),
    ("bytes", "B"),
    ("kb", "KB"),
    ("kilobyte", "KB"),
    ("kilobytes", "KB"),
    ("mb", "MB"),
    ("megabyte", "MB"),
    ("megabytes", "MB"),
    ("gb", "GB"),
    ("gigabyte", "GB"),
    ("gigabytes", "GB"),
    ("tb", "TB"),
    ("terabyte", "TB"),
    ("terabytes", "TB"),
    ("pb", "PB"),
    ("petabyte", "PB"),
    ("petabytes", "PB"),
    ("kib", "KiB"),
    ("kibibyte", "KiB"),
    ("kibibytes", "KiB"),
    ("mib", "MiB"),
    ("mebibyte", "MiB"),
    ("mebibytes", "MiB"),
    ("gib", "GiB"),
    ("gibibyte", "GiB"),
    ("gibibytes", "GiB"),
    ("tib", "TiB"),
    ("tebibyte", "TiB"),
    ("tebibytes", "TiB"),
    ("pib", "PiB"),
    ("pebibyte", "PiB"),
    ("pebibytes", "PiB"),
    ("kbit", "kbit"),
    ("kilobit", "kbit"),
    ("kilobits", "kbit"),
    ("mbit", "Mbit"),
    ("megabit", "Mbit"),
    ("megabits", "Mbit"),
    ("gbit", "Gbit"),
    ("gigabit", "Gbit"),
    ("gigabits", "Gbit"),
    ("bit/s", "bit/s"),
    ("bps", "bit/s"),
    ("bits per second", "bit/s"),
    ("kbit/s", "kbit/s"),
    ("kbps", "kbit/s"),
    ("kilobits per second", "kbit/s"),
    ("mbit/s", "Mbit/s"),
    ("mbps", "Mbit/s"),
    ("megabits per second", "Mbit/s"),
    ("gbit/s", "Gbit/s"),
    ("gbps", "Gbit/s"),
    ("gigabits per second", "Gbit/s"),
    ("tbit/s", "Tbit/s"),
    ("tbps", "Tbit/s"),
    ("terabits per second", "Tbit/s"),
    ("b/s", "B/s"),
    ("bytes per second", "B/s"),
    ("kb/s", "KB/s"),
    ("kilobytes per second", "KB/s"),
    ("mb/s", "MB/s"),
    ("megabytes per second", "MB/s"),
    ("gb/s", "GB/s"),
    ("gigabytes per second", "GB/s"),
    ("tb/s", "TB/s"),
    ("terabytes per second", "TB/s"),
    ("kib/s", "KiB/s"),
    ("mib/s", "MiB/s"),
    ("gib/s", "GiB/s"),
    ("µs", "µs"),
    ("μs", "µs"), // Greek mu, as often typed/pasted
    ("us", "µs"),
    ("microsecond", "µs"),
    ("microseconds", "µs"),
    ("ns", "ns"),
    ("nanosecond", "ns"),
    ("nanoseconds", "ns"),
    ("ms", "ms"),
    ("millisecond", "ms"),
    ("milliseconds", "ms"),
    ("s", "s"),
    ("sec", "s"),
    ("secs", "s"),
    ("second", "s"),
    ("seconds", "s"),
    ("min", "min"),
    ("mins", "min"),
    ("minute", "min"),
    ("minutes", "min"),
    ("h", "h"),
    ("hr", "h"),
    ("hrs", "h"),
    ("hour", "h"),
    ("hours", "h"),
    ("d", "d"),
    ("day", "d"),
    ("days", "d"),
    ("wk", "wk"),
    ("week", "wk"),
    ("weeks", "wk"),
    ("m/s", "m/s"),
    ("mps", "m/s"),
    ("km/h", "km/h"),
    ("kmh", "km/h"),
    ("kph", "km/h"),
    ("mph", "mph"),
    ("kn", "kn"),
    ("kt", "kn"),
    ("knot", "kn"),
    ("knots", "kn"),
    ("ft/s", "ft/s"),
    ("ml", "ml"),
    ("milliliter", "ml"),
    ("milliliters", "ml"),
    ("millilitre", "ml"),
    ("millilitres", "ml"),
    ("cl", "cl"),
    ("centiliter", "cl"),
    ("centiliters", "cl"),
    ("l", "L"),
    ("liter", "L"),
    ("liters", "L"),
    ("litre", "L"),
    ("litres", "L"),
    ("gal", "gal"),
    ("gallon", "gal"),
    ("gallons", "gal"),
    ("fl oz", "fl oz"),
    ("floz", "fl oz"),
    ("fluid ounce", "fl oz"),
    ("fluid ounces", "fl oz"),
];

fn unit_by_symbol(symbol: &str) -> Option<&'static Unit> {
    UNITS.iter().find(|unit| unit.symbol == symbol)
}

fn unit_by_alias(alias: &str) -> Option<&'static Unit> {
    ALIASES
        .iter()
        .find(|(name, _)| *name == alias)
        .and_then(|(_, symbol)| unit_by_symbol(symbol))
}

/// Convert between two units of one category. Temperature goes
/// through Celsius because its scales have offsets.
fn convert(value: f64, from: &Unit, to: &Unit) -> Option<f64> {
    if from.category != to.category {
        return None;
    }
    let result = if from.category == Category::Temperature {
        let celsius = match from.symbol {
            "°F" => (value - 32.0) * 5.0 / 9.0,
            "K" => value - 273.15,
            _ => value,
        };
        match to.symbol {
            "°F" => celsius * 9.0 / 5.0 + 32.0,
            "K" => celsius + 273.15,
            _ => celsius,
        }
    } else {
        value * from.to_base / to.to_base
    };
    if result.is_finite() {
        Some(result)
    } else {
        None
    }
}

fn try_conversion(query: &str) -> Option<Answer> {
    // Degree signs and the word "degrees" are decoration:
    // `72°F`, `72 degrees fahrenheit` both read as `72 f`.
    let cleaned = query
        .to_lowercase()
        .replace('°', "")
        .replace("degrees ", "")
        .replace("degree ", "");
    let chars: Vec<char> = cleaned.chars().collect();
    let mut pos = 0;
    while pos < chars.len() && chars[pos].is_whitespace() {
        pos += 1;
    }
    let mut sign = 1.0;
    if pos < chars.len() && (chars[pos] == '-' || chars[pos] == '−') {
        sign = -1.0;
        pos += 1;
    } else if pos < chars.len() && chars[pos] == '+' {
        pos += 1;
    }
    while pos < chars.len() && chars[pos].is_whitespace() {
        pos += 1;
    }
    let (magnitude, next) = scan_number(&chars, pos)?;
    let value = sign * magnitude;
    let rest: String = chars[next..].iter().collect();
    let rest = rest.trim_start();

    // Longest alias first, so `5 min in s` reads minutes and
    // `5 in in cm` reads inches, then the separator `in`.
    let mut aliases: Vec<&(&str, &str)> = ALIASES.iter().collect();
    aliases.sort_by_key(|(alias, _)| std::cmp::Reverse(alias.len()));
    for (alias, symbol) in aliases {
        let Some(after) = rest.strip_prefix(alias) else {
            continue;
        };
        // The unit must end at a word boundary, so `5 metersx`
        // and the `m` of `min` never match.
        if after.chars().next().is_some_and(|c| c.is_alphanumeric()) {
            continue;
        }
        let after = after.trim_start();
        let separator_len = if after.starts_with("in") || after.starts_with("to") {
            2
        } else {
            continue;
        };
        let target_text = &after[separator_len..];
        if !target_text
            .chars()
            .next()
            .is_some_and(|c| c.is_whitespace())
        {
            continue;
        }
        let Some(from) = unit_by_symbol(symbol) else {
            continue;
        };
        let Some(to) = unit_by_alias(target_text.trim()) else {
            continue;
        };
        let result = convert(value, from, to)?;
        return Some(Answer {
            text: format!("{} {}", format_number(result), to.symbol),
            detail: format!("{} {} in {}", format_number(value), from.symbol, to.symbol),
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(query: &str) -> Option<String> {
        local_answer(query).map(|answer| answer.text)
    }

    fn detail(query: &str) -> Option<String> {
        local_answer(query).map(|answer| answer.detail)
    }

    #[test]
    fn arithmetic_and_precedence() {
        assert_eq!(text("2+2").as_deref(), Some("4"));
        assert_eq!(text("2 + 3 * 4").as_deref(), Some("14"));
        assert_eq!(text("(2 + 3) * 4").as_deref(), Some("20"));
        assert_eq!(text("10 - 4 - 3").as_deref(), Some("3"));
        assert_eq!(text("100 / 10 / 2").as_deref(), Some("5"));
        assert_eq!(text("2^3^2").as_deref(), Some("512")); // right-assoc
        assert_eq!(text("-2^2").as_deref(), Some("-4"));
        assert_eq!(text("2^-2").as_deref(), Some("0.25"));
        assert_eq!(text("10 % 3").as_deref(), Some("1"));
        assert_eq!(text("2 * -3").as_deref(), Some("-6"));
        assert_eq!(text("--5 + 1").as_deref(), Some("6"));
        assert_eq!(text(".5 + .5").as_deref(), Some("1"));
        assert_eq!(text("5. + 1").as_deref(), Some("6"));
        assert_eq!(text("1e3 + 1").as_deref(), Some("1001"));
        assert_eq!(text("2×3").as_deref(), Some("6"));
        assert_eq!(text("6÷2").as_deref(), Some("3"));
        assert_eq!(text("=2+2").as_deref(), Some("4"));
        assert_eq!(text("2+2=").as_deref(), Some("4"));
    }

    #[test]
    fn implicit_multiplication_and_constants() {
        assert_eq!(text("2(3+4)").as_deref(), Some("14"));
        assert_eq!(text("(1+1)(2+2)").as_deref(), Some("8"));
        assert_eq!(text("2pi").as_deref(), Some("6.283185307"));
        assert_eq!(text("2 pi").as_deref(), Some("6.283185307"));
        assert_eq!(text("pi * 2").as_deref(), Some("6.283185307"));
        assert_eq!(text("3 sqrt(4)").as_deref(), Some("6"));
        assert_eq!(text("e^2").as_deref(), Some("7.389056099"));
    }

    #[test]
    fn functions() {
        assert_eq!(text("sqrt(16)").as_deref(), Some("4"));
        assert_eq!(text("sqrt(2)").as_deref(), Some("1.414213562"));
        assert_eq!(text("abs(-5)").as_deref(), Some("5"));
        assert_eq!(text("round(2.5)").as_deref(), Some("3"));
        assert_eq!(text("round(3.14159, 2)").as_deref(), Some("3.14"));
        assert_eq!(text("floor(2.9)").as_deref(), Some("2"));
        assert_eq!(text("ceil(2.1)").as_deref(), Some("3"));
        assert_eq!(text("min(3, 1, 2)").as_deref(), Some("1"));
        assert_eq!(text("max(3, 1, 2)").as_deref(), Some("3"));
        assert_eq!(text("sin(0)").as_deref(), Some("0"));
        assert_eq!(text("cos(0)").as_deref(), Some("1"));
        assert_eq!(text("tan(0)").as_deref(), Some("0"));
        assert_eq!(text("ln(e)").as_deref(), Some("1"));
        assert_eq!(text("log10(1000)").as_deref(), Some("3"));
        assert_eq!(text("log2(8)").as_deref(), Some("3"));
        assert_eq!(text("SQRT(9)").as_deref(), Some("3"));
    }

    #[test]
    fn percent() {
        assert_eq!(text("15% of 200").as_deref(), Some("30"));
        assert_eq!(text("15 percent of 200").as_deref(), Some("30"));
        assert_eq!(text("(10+5)% of 200").as_deref(), Some("30"));
        assert_eq!(text("50%").as_deref(), Some("0.5"));
        assert_eq!(text("200 * 10%").as_deref(), Some("20"));
        assert_eq!(text("10%3").as_deref(), Some("1")); // modulo
    }

    #[test]
    fn thousands_separators() {
        assert_eq!(text("1,000 + 2").as_deref(), Some("1002"));
        assert_eq!(text("1,000,000 / 4").as_deref(), Some("250000"));
        assert_eq!(text("min(1,2)").as_deref(), Some("1"));
        // The first comma is a thousands separator, the second
        // separates the arguments.
        assert_eq!(text("min(1,000,2)").as_deref(), Some("2"));
        assert_eq!(text("1,000 m in km").as_deref(), Some("1 km"));
    }

    #[test]
    fn formatting() {
        assert_eq!(text("0.1 + 0.2").as_deref(), Some("0.3"));
        assert_eq!(text("1/3").as_deref(), Some("0.3333333333"));
        assert_eq!(text("2/3").as_deref(), Some("0.6666666667"));
        assert_eq!(text("10/4").as_deref(), Some("2.5"));
        assert_eq!(text("0-0").as_deref(), Some("0"));
        assert_eq!(text("1000000*1000000").as_deref(), Some("1000000000000"));
        assert_eq!(text("10^20").as_deref(), Some("1e20"));
        assert_eq!(text("1/300000").as_deref(), Some("3.333333333e-6"));
        assert_eq!(text("123456789*9").as_deref(), Some("1111111101"));
        // A short exact fraction at large magnitude is
        // not rounded away by the significant-digit cap.
        assert_eq!(text("1234567890.5+0").as_deref(), Some("1234567890.5"));
        assert_eq!(text("9999999999.25+0").as_deref(), Some("9999999999.25"));
        assert_eq!(text("0.1 + 0.2").as_deref(), Some("0.3"));
    }

    #[test]
    fn length_conversions() {
        assert_eq!(text("5 ft in m").as_deref(), Some("1.524 m"));
        assert_eq!(text("5ft in m").as_deref(), Some("1.524 m"));
        assert_eq!(text("100 km to mi").as_deref(), Some("62.13711922 mi"));
        assert_eq!(text("1 mi in km").as_deref(), Some("1.609344 km"));
        assert_eq!(text("12 in in ft").as_deref(), Some("1 ft"));
        assert_eq!(text("5 inches in cm").as_deref(), Some("12.7 cm"));
        assert_eq!(text("1 yd in ft").as_deref(), Some("3 ft"));
        assert_eq!(text("100 cm in m").as_deref(), Some("1 m"));
        assert_eq!(text("2500 mm in m").as_deref(), Some("2.5 m"));
        assert_eq!(text("6 feet in inches").as_deref(), Some("72 in"));
        assert_eq!(detail("1 mi in km").as_deref(), Some("1 mi in km"));
    }

    #[test]
    fn mass_conversions() {
        assert_eq!(text("1 kg in lb").as_deref(), Some("2.204622622 lb"));
        assert_eq!(text("1 lb in kg").as_deref(), Some("0.45359237 kg"));
        assert_eq!(text("16 oz in lb").as_deref(), Some("1 lb"));
        assert_eq!(text("2 t in kg").as_deref(), Some("2000 kg"));
        assert_eq!(text("500 g in kg").as_deref(), Some("0.5 kg"));
        assert_eq!(text("150 pounds in kg").as_deref(), Some("68.0388555 kg"));
    }

    #[test]
    fn temperature_conversions() {
        assert_eq!(text("72 f to c").as_deref(), Some("22.22222222 °C"));
        assert_eq!(
            text("72 fahrenheit in celsius").as_deref(),
            Some("22.22222222 °C")
        );
        assert_eq!(text("0 c in f").as_deref(), Some("32 °F"));
        assert_eq!(text("-40 c to f").as_deref(), Some("-40 °F"));
        assert_eq!(text("273.15 k in c").as_deref(), Some("0 °C"));
        assert_eq!(text("100 c in k").as_deref(), Some("373.15 K"));
        assert_eq!(text("72°F in °C").as_deref(), Some("22.22222222 °C"));
        assert_eq!(
            text("72 degrees fahrenheit in celsius").as_deref(),
            Some("22.22222222 °C")
        );
    }

    #[test]
    fn data_conversions() {
        // Decimal prefixes are 1000-based, binary are 1024-based.
        assert_eq!(text("1 gb in mb").as_deref(), Some("1000 MB"));
        assert_eq!(text("1 gib in mib").as_deref(), Some("1024 MiB"));
        assert_eq!(text("1 kib in b").as_deref(), Some("1024 B"));
        assert_eq!(text("1 kb in b").as_deref(), Some("1000 B"));
        assert_eq!(text("8 bit in b").as_deref(), Some("1 B"));
        assert_eq!(text("2 tb in gb").as_deref(), Some("2000 GB"));
        assert_eq!(text("1500 mb in gb").as_deref(), Some("1.5 GB"));
    }

    #[test]
    fn data_rate_conversions() {
        // Connections are sold in bits, downloads show bytes:
        // the factor of 8 is the whole point.
        assert_eq!(text("100 Mbps in MB/s").as_deref(), Some("12.5 MB/s"));
        assert_eq!(text("12.5 MB/s in Mbps").as_deref(), Some("100 Mbit/s"));
        assert_eq!(text("1 Gbps in MB/s").as_deref(), Some("125 MB/s"));
        assert_eq!(text("300 kbps in KB/s").as_deref(), Some("37.5 KB/s"));
        assert_eq!(
            text("8 Mbit/s in MiB/s").as_deref(),
            Some("0.9536743164 MiB/s")
        );
        assert_eq!(
            text("100 megabits per second in megabytes per second").as_deref(),
            Some("12.5 MB/s")
        );
        // A rate is not a size: crossing categories stays a search.
        assert_eq!(text("100 Mbps in MB"), None);
        assert_eq!(text("100 MB in Mbps"), None);
    }

    #[test]
    fn time_speed_volume_conversions() {
        assert_eq!(text("2 h in min").as_deref(), Some("120 min"));
        assert_eq!(text("90 s in min").as_deref(), Some("1.5 min"));
        assert_eq!(text("1500 ms in s").as_deref(), Some("1.5 s"));
        assert_eq!(text("1500 µs in ms").as_deref(), Some("1.5 ms"));
        assert_eq!(text("2 ms in µs").as_deref(), Some("2000 µs"));
        assert_eq!(text("5 us in ns").as_deref(), Some("5000 ns"));
        assert_eq!(
            text("1.5 microseconds in nanoseconds").as_deref(),
            Some("1500 ns")
        );
        assert_eq!(text("2500000 ns in ms").as_deref(), Some("2.5 ms"));
        assert_eq!(text("1 d in h").as_deref(), Some("24 h"));
        assert_eq!(text("2 weeks in days").as_deref(), Some("14 d"));
        assert_eq!(text("100 km/h in mph").as_deref(), Some("62.13711922 mph"));
        assert_eq!(text("60 mph in km/h").as_deref(), Some("96.56064 km/h"));
        assert_eq!(text("10 m/s in km/h").as_deref(), Some("36 km/h"));
        assert_eq!(text("10 knots in km/h").as_deref(), Some("18.52 km/h"));
        assert_eq!(text("500 ml in l").as_deref(), Some("0.5 L"));
        assert_eq!(text("1 gal in l").as_deref(), Some("3.785411784 L"));
        assert_eq!(text("2 l in ml").as_deref(), Some("2000 ml"));
    }

    #[test]
    fn base_conversions() {
        assert_eq!(text("255 in hex").as_deref(), Some("0xff"));
        assert_eq!(text("255 to hexadecimal").as_deref(), Some("0xff"));
        assert_eq!(text("0xff in decimal").as_deref(), Some("255"));
        assert_eq!(text("0XFF in dec").as_deref(), Some("255"));
        assert_eq!(text("10 in binary").as_deref(), Some("0b1010"));
        assert_eq!(text("0b1010 in decimal").as_deref(), Some("10"));
        assert_eq!(text("64 in octal").as_deref(), Some("0o100"));
        assert_eq!(text("0o100 to hex").as_deref(), Some("0x40"));
        assert_eq!(text("0 in hex").as_deref(), Some("0x0"));
        assert_eq!(text("-255 in hex").as_deref(), Some("-0xff"));
        assert_eq!(text("-0xff in decimal").as_deref(), Some("-255"));
        assert_eq!(text("1,000 in hex").as_deref(), Some("0x3e8"));
        assert_eq!(text("0xff_ff in decimal").as_deref(), Some("65535"));
        assert_eq!(detail("255 TO HEX").as_deref(), Some("255 in hex"));
        assert_eq!(detail("0XFF in dec").as_deref(), Some("0xff in decimal"));
        for query in [
            "255 hex",          // no separator: stays a search
            "0xff",             // bare literal: stays a search
            "ff in decimal",    // unprefixed hex is ambiguous
            "255.5 in hex",     // whole numbers only
            "0b2 in decimal",   // digit outside the base
            "0x in hex",        // no digits
            "255 in base64",    // not a base Pico answers
            "1,00 in hex",      // broken thousands grouping
            "0x_ff in decimal", // grouping mark with nothing before it
            "255 in hex please",
        ] {
            assert_eq!(text(query), None, "query: {query:?}");
        }
    }

    #[test]
    fn base64_conversions() {
        assert_eq!(text("base64 encode hello").as_deref(), Some("aGVsbG8="));
        assert_eq!(
            text("base64 encode hello world").as_deref(),
            Some("aGVsbG8gd29ybGQ=")
        );
        assert_eq!(text("base64 decode aGVsbG8=").as_deref(), Some("hello"));
        assert_eq!(text("base64 decode Zm9v").as_deref(), Some("foo"));
        assert_eq!(text("base64  decode   Zm9v").as_deref(), Some("foo"));
        assert_eq!(text("base64 decode Zg==").as_deref(), Some("f"));
        // URL-safe alphabet, padding omitted, as in URL tokens.
        assert_eq!(text("base64 decode aGVsbG8").as_deref(), Some("hello"));
        assert_eq!(
            text("base64 decode PDw_Pz8-Pg==").as_deref(),
            Some("<<???>>")
        );
        assert_eq!(
            detail("base64 decode Zm9v").as_deref(),
            Some("base64 decode Zm9v")
        );
        for query in [
            "base64",                  // no verb or payload
            "base64 hello",            // no verb: stays a search
            "base64 encode",           // no payload
            "base64 decode",           // no payload
            "base64 decode Zm9v Yg==", // one token only
            "base64 decode Zm9v!",     // outside the alphabet
            "base64 decode Z===",      // excess padding
            "base64 decode Zg=",       // padding off the quantum
            "base64 decode Zh==",      // non-zero pad bits
            "base64 decode PDw/Pz8-",  // mixed alphabets
            "base64 decode /w==",      // not UTF-8 text
            "base64 decode Cg==",      // control character only
            "base64 frobnicate hello", // unknown verb
        ] {
            assert_eq!(text(query), None, "query: {query:?}");
        }
    }

    #[test]
    fn base32_conversions() {
        // RFC 4648 test vectors, both ways.
        for (plain, coded) in [
            ("f", "MY======"),
            ("fo", "MZXQ===="),
            ("foo", "MZXW6==="),
            ("foob", "MZXW6YQ="),
            ("fooba", "MZXW6YTB"),
            ("foobar", "MZXW6YTBOI======"),
            ("hello", "NBSWY3DP"),
        ] {
            assert_eq!(
                text(&format!("base32 encode {plain}")).as_deref(),
                Some(coded)
            );
            assert_eq!(
                text(&format!("base32 decode {coded}")).as_deref(),
                Some(plain)
            );
        }
        // Padding omitted, small letters, grouped spelling.
        assert_eq!(text("base32 decode mzxw6ytb").as_deref(), Some("fooba"));
        assert_eq!(text("base32 decode NBSW Y3DP").as_deref(), Some("hello"));
        assert_eq!(text("base32 decode NBSW-Y3DP").as_deref(), Some("hello"));
        // The payload never rides in the detail row.
        let row = detail("base32 decode NBSWY3DP").unwrap_or_default();
        assert!(!row.contains("NBSWY3DP"), "detail: {row}");
        for query in [
            "base32",                  // no verb or payload
            "base32 hello",            // no verb: stays a search
            "base32 encode",           // no payload
            "base32 decode",           // no payload
            "base32 decode M",         // 1-char final group
            "base32 decode MZX",       // 3-char final group
            "base32 decode MZXW6Y",    // 6-char final group
            "base32 decode MZXW6YT0",  // 0 not in alphabet
            "base32 decode MZXW6YT1",  // 1 not in alphabet
            "base32 decode MZXW6YT8",  // 8 not in alphabet
            "base32 decode MY=====",   // short padding
            "base32 decode MY=======", // excess padding
            "base32 decode MZ======",  // non-zero pad bits
            "base32 decode MZXW6YTB=", // pad on a full group
            "base32 decode //8=",      // outside the alphabet
            "base32 frobnicate hello", // unknown verb
        ] {
            assert_eq!(text(query), None, "query: {query:?}");
        }
    }

    #[test]
    fn url_codec_conversions() {
        assert_eq!(text("url encode a b&c=d").as_deref(), Some("a%20b%26c%3Dd"));
        assert_eq!(text("url encode Az09-._~").as_deref(), Some("Az09-._~"));
        // Reserved delimiters never stay bare in a component.
        assert_eq!(text("url encode a/b?c#d").as_deref(), Some("a%2Fb%3Fc%23d"));
        // Non-ASCII encodes as its UTF-8 bytes.
        assert_eq!(text("url encode caf\u{e9}").as_deref(), Some("caf%C3%A9"));
        assert_eq!(text("url decode a%20b%26c%3Dd").as_deref(), Some("a b&c=d"));
        assert_eq!(text("url decode a%2fb").as_deref(), Some("a/b"));
        // Plus is a literal plus, never a guessed space.
        assert_eq!(text("url decode a+b").as_deref(), Some("a+b"));
        assert_eq!(
            detail("url decode a%20b").as_deref(),
            Some("url decode a%20b")
        );
        for query in [
            "url",                // no verb or payload
            "url a b",            // no verb: stays a search
            "url encode",         // no payload
            "url decode",         // no payload
            "url decode a%2",     // truncated escape
            "url decode a%zz",    // non-hex escape
            "url decode %ff",     // not UTF-8 text
            "url decode %0a",     // control character
            "url frobnicate a b", // unknown verb
        ] {
            assert_eq!(text(query), None, "query: {query:?}");
        }
    }

    #[test]
    fn hex_conversions() {
        assert_eq!(text("hex encode hello").as_deref(), Some("68656c6c6f"));
        assert_eq!(text("hex encode a b").as_deref(), Some("612062"));
        assert_eq!(text("hex encode caf\u{e9}").as_deref(), Some("636166c3a9"));
        assert_eq!(text("hex decode 68656c6c6f").as_deref(), Some("hello"));
        assert_eq!(text("hex decode 48656C6C6F").as_deref(), Some("Hello"));
        assert_eq!(text("hex decode 0x6869").as_deref(), Some("hi"));
        assert_eq!(
            detail("hex decode 6869").as_deref(),
            Some("hex decode 6869")
        );
        for query in [
            "hex",               // no verb or payload
            "hex hello",         // no verb: stays a search
            "hex encode",        // no payload
            "hex decode",        // no payload
            "hex decode 686",    // odd length
            "hex decode 68zz",   // non-hex digits
            "hex decode 68 69",  // one token only
            "hex decode ff",     // not UTF-8 text
            "hex decode 0a",     // control character
            "hex decode 0x",     // prefix with no digits
            "hex frobnicate hi", // unknown verb
        ] {
            assert_eq!(text(query), None, "query: {query:?}");
        }
    }

    #[test]
    fn sha256_hashes_text_without_echoing_it() {
        // Standard test digests (FIPS 180-4 examples): the
        // message is the exact UTF-8 bytes, no newline added.
        assert_eq!(
            text("sha256 abc").as_deref(),
            Some("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
        );
        assert_eq!(
            text("sha256 hello world").as_deref(),
            Some("b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9")
        );
        assert_eq!(
            text("SHA-256 abc").as_deref(),
            Some("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
        );
        // Inner spaces are message bytes; the detail row
        // names the count and never echoes the text.
        assert_eq!(
            detail("sha256 a b").as_deref(),
            Some("SHA-256 \u{b7} 3 bytes")
        );
        assert_eq!(detail("sha256 a").as_deref(), Some("SHA-256 \u{b7} 1 byte"));
        for query in [
            "sha256",        // no payload
            "sha-256",       // no payload
            "sha256sum abc", // keyword must stand alone
            "sha512 abc",    // only SHA-256 is offered
        ] {
            assert_eq!(text(query), None, "query: {query:?}");
        }
    }

    #[test]
    fn cidr_blocks_read_range_mask_and_hosts() {
        let a = local_answer("cidr 192.168.1.10/24").expect("cidr answers");
        assert_eq!(a.text, "192.168.1.0 \u{2013} 192.168.1.255");
        assert_eq!(
            a.detail,
            "CIDR /24 \u{b7} mask 255.255.255.0 \u{b7} 256 addresses \u{b7} 254 usable hosts"
        );
        // Host bits in the given address are masked off.
        assert_eq!(
            text("cidr 192.168.10.77/27").as_deref(),
            Some("192.168.10.64 \u{2013} 192.168.10.95")
        );
        assert_eq!(
            text("CIDR 10.0.0.0/8").as_deref(),
            Some("10.0.0.0 \u{2013} 10.255.255.255")
        );
        let all = local_answer("cidr 0.0.0.0/0").expect("/0 answers");
        assert!(
            all.detail.contains("4,294,967,296 addresses"),
            "{}",
            all.detail
        );
        let p2p = local_answer("cidr 10.0.0.1/31").expect("/31 answers");
        assert_eq!(p2p.text, "10.0.0.0 \u{2013} 10.0.0.1");
        assert!(p2p.detail.contains("point-to-point"), "{}", p2p.detail);
        let host = local_answer("cidr 10.0.0.1/32").expect("/32 answers");
        assert_eq!(host.text, "10.0.0.1 \u{2013} 10.0.0.1");
        assert!(host.detail.contains("single host"), "{}", host.detail);
        for bad in [
            "cidr 192.168.1.1/33",
            "cidr 192.168.1.256/24",
            "cidr 192.168.01.1/24",
            "cidr 192.168.1/24",
            "cidr 192.168.1.1",
            "cidr 192.168.1.1/",
            "cidr /24",
            "cidr 192.168.1.1/24 extra",
            "cidr ::1/128",
            "192.168.1.0/24",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn entropy_reads_length_and_set_never_a_password() {
        assert_eq!(text("entropy 16").as_deref(), Some("104.9 bits"));
        assert_eq!(text("entropy 6 words").as_deref(), Some("77.5 bits"));
        assert_eq!(text("entropy 12 alnum").as_deref(), Some("71.5 bits"));
        assert_eq!(text("entropy 4 digits").as_deref(), Some("13.3 bits"));
        assert!(
            detail("entropy 16").is_some_and(|d| d.contains("only if chosen at random")
                && d.contains("never type a real password here"))
        );
        for bad in [
            "entropy",
            "entropy 0",
            "entropy -1",
            "entropy 1.5",
            "entropy 016",
            "entropy 16 symbols",
            "entropy 16 printable extra",
            "entropy 65 words",
            "entropy hunter2",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn mac_addresses_regroup_and_read_their_two_bits() {
        assert_eq!(
            text("mac 00-50-56-AB-CD-EF").as_deref(),
            Some("00:50:56:ab:cd:ef")
        );
        assert_eq!(
            text("mac 0050.56ab.cdef").as_deref(),
            Some("00:50:56:ab:cd:ef")
        );
        assert_eq!(
            text("mac 005056abcdef").as_deref(),
            Some("00:50:56:ab:cd:ef")
        );
        assert!(
            detail("mac 00:50:56:ab:cd:ef").is_some_and(|d| d.contains("Unicast")
                && d.contains("universally administered")
                && d.contains("prefix 00:50:56")
                && d.contains("00-50-56-AB-CD-EF")
                && d.contains("0050.56ab.cdef"))
        );
        // Second hex digit 2/6/a/e: locally administered unicast.
        assert!(
            detail("mac 52:54:00:12:34:56").is_some_and(|d| d.contains("Unicast")
                && d.contains("locally administered")
                && !d.contains("prefix"))
        );
        assert!(detail("mac 01:00:5e:01:01:0a")
            .is_some_and(|d| d.contains("Multicast") && d.contains("universally administered")));
        assert!(detail("mac 33:33:00:00:00:01")
            .is_some_and(|d| d.contains("Multicast") && d.contains("locally administered")));
        assert!(detail("mac ff:ff:ff:ff:ff:ff").is_some_and(|d| d.contains("Broadcast")));
        assert!(detail("mac 00:00:00:00:00:00").is_some_and(|d| d.contains("not a real interface")));
        for bad in [
            "mac",
            "mac 00:50:56:ab:cd",
            "mac 00:50:56:ab:cd:ef:11:22",
            "mac 0:50:56:ab:cd:ef",
            "mac 00:50-56:ab:cd:ef",
            "mac 0050.56ab",
            "mac 005056abcde",
            "mac 005056abcdef0",
            "mac 00:50:56:ab:cd:gg",
            "mac 00:50:56:ab:cd:ef extra",
            "00:50:56:ab:cd:ef",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn html_text_escapes_and_decodes_locally() {
        assert_eq!(
            text("html escape <b>\"x\"</b> & 'y'").as_deref(),
            Some("&lt;b&gt;&quot;x&quot;&lt;/b&gt; &amp; &#39;y&#39;")
        );
        // Accents and emoji stay literal UTF-8; nothing to do
        // still answers, and says so.
        assert_eq!(text("html escape café €").as_deref(), Some("café €"));
        assert!(detail("html escape café").is_some_and(|d| d.contains("Nothing needed escaping")));
        assert!(detail("html escape <b>").is_some_and(|d| d.contains("not a script or URL")));
        assert_eq!(
            text("html decode &lt;b&gt; &amp; &#65; &#x42; &copy; &#39;").as_deref(),
            Some("<b> & A B \u{a9} '")
        );
        assert_eq!(
            text("html decode fish &amp; chips").as_deref(),
            Some("fish & chips")
        );
        for bad in [
            "html",
            "html escape",
            "html decode plain text",
            "html decode &unknown;",
            "html decode &amp chips",
            "html decode &#0;",
            "html decode &#128;",
            "html decode &#xD800;",
            "html decode &#x110000;",
            "html decode &#xZZ;",
            "html encode <b>",
            "<b>&</b>",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn titles_slugify_with_dropped_letters_named() {
        assert_eq!(text("slug Héllo Wörld!").as_deref(), Some("hello-world"));
        // Combining accents fold like precomposed ones;
        // apostrophes vanish, & reads as "and", runs of
        // punctuation collapse to one hyphen.
        assert_eq!(
            text("slug Beginner's Guide: Fish & Chips -- Part 2").as_deref(),
            Some("beginners-guide-fish-and-chips-part-2")
        );
        assert_eq!(
            text("slug Straße Æsop Œuvre").as_deref(),
            Some("strasse-aesop-oeuvre")
        );
        assert_eq!(text("slug Cafe\u{301} Menu").as_deref(), Some("cafe-menu"));
        assert_eq!(
            text("slug already-a-slug").as_deref(),
            Some("already-a-slug")
        );
        assert!(detail("slug already-a-slug").is_some_and(|d| d.contains("Already")));
        // Non-Latin letters are dropped, and the row says so.
        assert_eq!(text("slug Café 北京").as_deref(), Some("cafe"));
        assert!(detail("slug Café 北京").is_some_and(|d| d.contains("2 letters")));
        for bad in ["slug", "slug !!!", "slug 北京", "hello-world"] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn exit_codes_read_signal_and_shell_meanings() {
        assert_eq!(text("exit 0").as_deref(), Some("Success"));
        assert_eq!(text("exit 126").as_deref(), Some("Cannot execute"));
        assert_eq!(text("exit 127").as_deref(), Some("Command not found"));
        assert_eq!(text("exit 137").as_deref(), Some("SIGKILL (signal 9)"));
        assert!(detail("exit 137")
            .is_some_and(|d| d.contains("128 + 9") && d.contains("out of memory")));
        assert_eq!(text("exit 139").as_deref(), Some("SIGSEGV (signal 11)"));
        assert_eq!(text("exit 143").as_deref(), Some("SIGTERM (signal 15)"));
        assert_eq!(text("exit 130").as_deref(), Some("SIGINT (signal 2)"));
        // Negative and named forms read the same signal.
        assert_eq!(text("exit -9").as_deref(), Some("SIGKILL (signal 9)"));
        assert_eq!(text("exit SIGTERM").as_deref(), Some("SIGTERM (signal 15)"));
        assert_eq!(text("exit kill").as_deref(), Some("SIGKILL (signal 9)"));
        // Small codes are the program's own; no meaning invented.
        assert_eq!(text("exit 42").as_deref(), Some("Program's own code 42"));
        assert!(detail("exit 42").is_some_and(|d| d.contains("no universal meaning")));
        assert_eq!(text("exit 255").as_deref(), Some("Overloaded failure"));
        for bad in [
            "exit",
            "exit 256",
            "exit 0137",
            "exit -0",
            "exit -32",
            "exit 137 now",
            "exit SIGFOO",
            "exit 1.5",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn dns_record_types_read_by_name_number_and_purpose() {
        assert_eq!(
            text("dns MX").as_deref(),
            Some("MX \u{2014} the domain's mail servers")
        );
        assert!(detail("dns MX")
            .is_some_and(|d| d.contains("type 15") && d.contains("lowest preference first")));
        // Number and purpose word answer back the same type.
        assert_eq!(text("dns 15"), text("dns MX"));
        assert_eq!(text("dns mail"), text("dns MX"));
        assert_eq!(text("dns ipv6"), text("dns AAAA"));
        assert_eq!(text("dns alias"), text("dns cname"));
        assert!(detail("dns CNAME").is_some_and(|d| d.contains("cannot sit at the zone apex")));
        assert!(detail("dns CAA").is_some_and(|d| d.contains("every authority may issue")));
        for bad in [
            "dns",
            "dns FOO",
            "dns MX extra",
            "dns 999",
            "dns 015",
            "dns -1",
            "dns example.com",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn csp_words_read_directives_and_sources() {
        assert_eq!(
            text("csp script-src").as_deref(),
            Some("script-src \u{2014} where JavaScript may load and run from")
        );
        assert!(detail("csp default-src").is_some_and(|d| d.contains("does not cover base-uri")));
        assert_eq!(text("csp 'self'"), text("csp self"));
        assert!(text("csp unsafe-inline").is_some_and(|t| t.starts_with("'unsafe-inline'")));
        assert!(detail("csp unsafe-inline").is_some_and(|d| d.contains("ignored entirely")));
        assert!(detail("csp frame-ancestors")
            .is_some_and(|d| d.contains("ignored when delivered in a meta element")));
        // A pasted nonce or hash is read by prefix, never echoed.
        let a = local_answer("csp 'nonce-r4nd0mValue=='").expect("nonce answers");
        assert!(!a.text.contains("r4nd0m") && !a.detail.contains("r4nd0m"));
        assert!(a.detail.contains("fresh for every response"));
        let h = local_answer("csp sha256-abcDEF123=").expect("hash answers");
        assert!(!h.text.contains("abcDEF") && !h.detail.contains("abcDEF"));
        for bad in [
            "csp",
            "csp foo-src",
            "csp script-src 'self'",
            "csp *",
            "csp nonce-",
            "csp example.com",
            "csp 'unsafe-inline",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn cache_directives_read_meaning_and_seconds() {
        assert_eq!(
            text("cache no-cache").as_deref(),
            Some("no-cache \u{2014} may store, but check before every reuse")
        );
        assert!(detail("cache no-cache").is_some_and(|d| d.contains("directive is no-store")));
        assert_eq!(
            text("cache max-age=3600").as_deref(),
            Some("max-age=3600 \u{2014} 1 hour")
        );
        assert_eq!(
            text("cache max-age=31536000").as_deref(),
            Some("max-age=31536000 \u{2014} 365 days")
        );
        assert_eq!(
            text("CACHE stale-while-revalidate=90061").as_deref(),
            Some("stale-while-revalidate=90061 \u{2014} 1 day 1 hour 1 minute 1 second")
        );
        assert!(text("cache max-age").is_some_and(|t| t.starts_with("max-age=N")));
        assert!(detail("cache private").is_some_and(|d| d.contains("shared caches must not")));
        for bad in [
            "cache",
            "cache foo",
            "cache public, max-age=60",
            "cache no-store=1",
            "cache max-age=-1",
            "cache max-age=1.5",
            "cache max-age=03600",
            "cache max-age=",
            "cache max-age=1000000000",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn cookie_attributes_read_meaning_and_requirements() {
        assert_eq!(
            text("cookie SameSite=Strict").as_deref(),
            Some("SameSite=Strict \u{2014} same site only")
        );
        assert_eq!(text("cookie strict"), text("cookie samesite=strict"));
        assert!(detail("cookie SameSite=None").is_some_and(|d| d.contains("Secure must be set")));
        assert!(detail("cookie Partitioned").is_some_and(|d| d.contains("Secure must be set")));
        assert!(detail("cookie HttpOnly").is_some_and(|d| d.contains("document.cookie")));
        assert!(detail("cookie Domain=example.com").is_some_and(|d| d.contains("host-only")));
        assert!(!detail("cookie Domain=example.com").is_some_and(|d| d.contains("example.com")));
        assert_eq!(
            text("cookie Max-Age=3600").as_deref(),
            Some("Max-Age=3600 \u{2014} 1 hour")
        );
        assert!(text("cookie max-age=0").is_some_and(|t| t.contains("deletes")));
        assert!(detail("cookie __Host-").is_some_and(|d| d.contains("Path=/")));
        for bad in [
            "cookie",
            "cookie foo",
            "cookie Secure=1",
            "cookie SameSite=Sometimes",
            "cookie Path=docs",
            "cookie Max-Age=03600",
            "cookie Max-Age=1.5",
            "cookie session=abc; Secure",
            "cookie Secure HttpOnly",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn http_methods_read_safety_idempotency_and_caching() {
        assert_eq!(
            text("method PUT").as_deref(),
            Some("PUT \u{2014} replace the whole resource")
        );
        assert_eq!(text("method put"), text("METHOD Put"));
        assert!(detail("method GET").is_some_and(|d| d.contains("safe, idempotent and cacheable")));
        assert!(detail("method POST").is_some_and(|d| d.contains("not idempotent")));
        assert!(detail("method DELETE").is_some_and(|d| d.contains("already gone")));
        assert!(detail("method OPTIONS").is_some_and(|d| d.contains("preflight")));
        for bad in [
            "method",
            "method BREW",
            "method GET /index.html",
            "method GETS",
            "methods GET",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn cors_headers_read_wildcard_and_credential_traps() {
        assert_eq!(
            text("cors allow-origin=*").as_deref(),
            Some("Access-Control-Allow-Origin: * \u{2014} any origin may read")
        );
        assert!(detail("cors allow-origin=*")
            .is_some_and(|d| d.contains("with credentials the browser refuses")));
        assert_eq!(
            text("cors Access-Control-Allow-Origin"),
            text("CORS allow-origin")
        );
        assert!(detail("cors credentials").is_some_and(|d| d.contains("only the value true")));
        assert!(
            detail("cors allow-headers").is_some_and(|d| d.contains("never covers Authorization"))
        );
        assert!(detail("cors preflight").is_some_and(|d| d.contains("carries no credentials")));
        assert_eq!(
            text("cors max-age=600").as_deref(),
            Some("Access-Control-Max-Age \u{2014} 10 minutes")
        );
        for bad in [
            "cors",
            "cors allow-origin=https://example.com",
            "cors max-age=-1",
            "cors max-age=0600",
            "cors allow-credentials=false",
            "cors banana",
            "cors allow-origin extra",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn keys_read_key_code_and_legacy_number() {
        assert_eq!(
            text("key Enter").as_deref(),
            Some("key \"Enter\" \u{b7} code \"Enter\" \u{b7} legacy keyCode 13")
        );
        assert_eq!(text("keycode 13"), text("key enter"));
        assert_eq!(
            text("key Space").as_deref(),
            Some("key \" \" (one space) \u{b7} code \"Space\" \u{b7} legacy keyCode 32")
        );
        assert_eq!(
            text("key a").as_deref(),
            Some("key \"a\" \u{b7} code \"KeyA\" \u{b7} legacy keyCode 65")
        );
        assert_eq!(text("keycode 65"), text("key a"));
        assert_eq!(
            text("key 1").as_deref(),
            Some("key \"1\" \u{b7} code \"Digit1\" \u{b7} legacy keyCode 49")
        );
        assert!(detail("key Shift").is_some_and(|d| d.contains("cannot tell the sides apart")));
        assert!(detail("key ;").is_some_and(|d| d.contains("never standard")));
        assert!(detail("keycode 229").is_some_and(|d| d.contains("isComposing")));
        assert!(text("key F5").is_some_and(|t| t.contains("legacy keyCode 116")));
        assert!(text("key NumpadEnter").is_some_and(|t| t.contains("legacy keyCode 13")));
        for bad in [
            "key",
            "key banana",
            "key Enter extra",
            "keycode 013",
            "keycode 999",
            "key F25",
            "key F05",
            "key NumpadX",
            "keys Enter",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn cross_origin_policies_read_values_and_isolation_pair() {
        assert_eq!(
            text("coop same-origin").as_deref(),
            Some("same-origin \u{2014} only same-origin windows share a browsing context group")
        );
        assert!(detail("coop same-origin")
            .is_some_and(|d| d.contains("half of cross-origin isolation")));
        assert_eq!(
            text("Cross-Origin-Embedder-Policy require-corp"),
            text("COEP Require-Corp")
        );
        assert!(detail("coep credentialless")
            .is_some_and(|d| d.contains("without credentials") || d.contains("no cookies")));
        assert!(detail("corp same-site").is_some_and(|d| d.contains("subdomains")));
        assert!(detail("coop unsafe-none").is_some_and(|d| d.contains("tabnabbing")));
        for bad in [
            "coop",
            "coop same-site",
            "coep same-origin",
            "corp require-corp",
            "coop same-origin; report-to=x",
            "coop same-origin extra",
            "cross-origin same-origin",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn isbn_checks_and_converts_both_forms() {
        assert_eq!(text("isbn 0-306-40615-2").as_deref(), Some("9780306406157"));
        assert_eq!(
            text("isbn 978-0-306-40615-7").as_deref(),
            Some("0306406152")
        );
        // X check digit, either case; converts to a plain digit.
        assert_eq!(text("isbn 0-8044-2957-X"), text("ISBN 080442957x"));
        assert_eq!(text("isbn 0-8044-2957-X").as_deref(), Some("9780804429573"));
        // 979 has no ISBN-10 form and says so.
        assert!(detail("isbn 979-10-90636-07-1").is_some_and(|d| d.contains("no ISBN-10 form")));
        // Wrong check digit names the expected one, both forms.
        assert_eq!(
            text("isbn 0-306-40615-3").as_deref(),
            Some("check digit wrong \u{2014} expected 2, not 3")
        );
        assert_eq!(
            text("isbn 9780306406158").as_deref(),
            Some("check digit wrong \u{2014} expected 7, not 8")
        );
        for bad in [
            "isbn",
            "isbn 030640615",
            "isbn 978030640615",
            "isbn 9771234567898",
            "isbn 0-306-4061X-2",
            "isbn 978030640615X",
            "isbn hello world",
            "isbn 0-306-40615-2 extra",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn frame_options_read_values_and_the_obsolete_trap() {
        assert_eq!(
            text("frame deny").as_deref(),
            Some("DENY \u{2014} no framing at all")
        );
        assert_eq!(text("X-Frame-Options SAMEORIGIN"), text("frame sameorigin"));
        assert!(detail("frame sameorigin").is_some_and(|d| d.contains("every ancestor frame")));
        assert_eq!(
            text("frame allow-from").as_deref(),
            Some("ALLOW-FROM \u{2014} obsolete, ignored")
        );
        // A pasted origin reads but is never echoed back.
        let pasted = detail("frame allow-from https://partner.example").unwrap_or_default();
        assert!(pasted.contains("ignore the whole header"));
        assert!(!pasted.contains("partner.example"));
        for bad in [
            "frame",
            "frame allow",
            "frame same-origin",
            "frame deny extra",
            "frame allow-from partner.example",
            "frame allow-from https://a.example https://b.example",
            "x-frame deny",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn iban_checks_length_and_mod97_without_echoing_the_account() {
        assert_eq!(
            text("iban GB82 WEST 1234 5698 7654 32").as_deref(),
            Some("valid IBAN \u{2014} GB, 22 characters")
        );
        assert_eq!(
            text("iban de89 3704 0044 0532 0130 00"),
            text("iban DE89370400440532013000")
        );
        assert_eq!(
            text("iban NO93 8601 1117 947").as_deref(),
            Some("valid IBAN \u{2014} NO, 15 characters")
        );
        // One digit changed: the expected check digits are named,
        // the account part never appears in either row.
        let wrong = local_answer("iban GB82 WEST 1234 5698 7654 33").unwrap_or(Answer {
            text: String::new(),
            detail: String::new(),
        });
        assert!(
            wrong.text.starts_with("check digits wrong"),
            "{}",
            wrong.text
        );
        assert!(!wrong.text.contains("7654") && !wrong.detail.contains("7654"));
        let valid = detail("iban GB82 WEST 1234 5698 7654 32").unwrap_or_default();
        assert!(valid.contains("not that the account exists"));
        assert!(!valid.contains("1234"));
        assert_eq!(
            text("iban DE89 3704 0044 0532 0130").as_deref(),
            Some("length wrong \u{2014} DE IBANs are 22 characters, not 20")
        );
        for bad in [
            "iban",
            "iban GB82",
            "iban XX82 WEST 1234 5698 7654 32",
            "iban G182 WEST 1234 5698 7654 32",
            "iban GBXX WEST 1234 5698 7654 32",
            "iban GB82 WEST 1234 5698 7654 3!",
            "GB82 WEST 1234 5698 7654 32",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn sri_tokens_read_shape_strength_and_the_weak_trap() {
        let sha384 = "sha384-oqVuAfXRKap7fdgcCY5uykM6+R9GqQ8K/uxy9rx7HNQlGYl1kPzQho1wx4JwY8wC";
        assert_eq!(
            text(&format!("sri {sha384}")).as_deref(),
            Some("valid sha384 integrity \u{2014} 48-byte digest")
        );
        assert_eq!(
            text("integrity sha256-47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=").as_deref(),
            Some("valid sha256 integrity \u{2014} 32-byte digest")
        );
        let sha512 = format!("sha512-{}==", "A".repeat(86));
        assert_eq!(
            text(&format!("sri {sha384} {sha512}")).as_deref(),
            Some("2 integrity tokens \u{2014} sha512 decides")
        );
        assert_eq!(
            text(&format!("sri {sha384} {sha384}")).as_deref(),
            Some("2 integrity tokens \u{2014} any sha384 match passes")
        );
        // A weak token alone pins nothing; beside a real one it
        // is named as ignored, and no digest is echoed.
        assert_eq!(
            text("sri md5-1B2M2Y8AsgTpgAmY7PhCfg==").as_deref(),
            Some("md5 \u{2014} not an integrity algorithm")
        );
        let mixed =
            detail(&format!("sri sha1-2jmj7l5rSw0yVb/vlWAYkK/YBwk= {sha384}")).unwrap_or_default();
        assert!(mixed.contains("the sha1 token is ignored"), "{mixed}");
        assert!(!mixed.contains("oqVuAfXR"));
        assert_eq!(
            text("sri sha384-abc").as_deref(),
            Some("digest length wrong \u{2014} sha384 is 64 base64 characters, not 3")
        );
        assert!(text(&format!("sri sha256-{}", "A".repeat(44)))
            .is_some_and(|t| t.starts_with("digest padding wrong")));
        for bad in [
            "sri",
            "sri sha384",
            "sri sha999-AAAA",
            "sri sha384-!!!!",
            "sri notahash",
            "integrity",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn etag_reads_strength_and_both_comparisons() {
        assert_eq!(
            text("etag \"33a64df5\"").as_deref(),
            Some("valid strong ETag \u{2014} 8-character opaque value")
        );
        assert_eq!(
            text("etag W/\"0815\"").as_deref(),
            Some("valid weak ETag \u{2014} 4-character opaque value")
        );
        assert_eq!(
            text("etag \"abc\" \"abc\"").as_deref(),
            Some("match \u{2014} strong and weak comparison both pass")
        );
        assert_eq!(
            text("etag W/\"abc\" \"abc\"").as_deref(),
            Some("weak match only \u{2014} strong comparison fails")
        );
        assert_eq!(
            text("etag \"abc\" \"abd\"").as_deref(),
            Some("no match \u{2014} different opaque values")
        );
        assert_eq!(
            text("etag w/\"abc\"").as_deref(),
            Some("lowercase w/ \u{2014} not a weak tag")
        );
        assert_eq!(
            text("etag abc123").as_deref(),
            Some("unquoted \u{2014} not an ETag value")
        );
        assert_eq!(
            text("etag *").as_deref(),
            Some("* \u{2014} not an ETag value")
        );
        let d = detail("etag W/\"secretvalue\"").unwrap_or_default();
        assert!(!d.contains("secretvalue"), "{d}");
        for bad in [
            "etag",
            "etag 'abc'",
            "etag \"a b\"",
            "etag \"abc\" \"abc\" \"abc\"",
            "etag W/abc",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn barcodes_check_and_supply_the_check_digit() {
        assert_eq!(
            text("ean 4006381333931").as_deref(),
            Some("valid EAN-13 \u{2014} check digit 1")
        );
        assert_eq!(text("ean 400638133393").as_deref(), Some("4006381333931"));
        assert_eq!(
            text("ean 96385074").as_deref(),
            Some("valid EAN-8 \u{2014} check digit 4")
        );
        assert_eq!(text("ean 9638507").as_deref(), Some("96385074"));
        assert_eq!(
            text("upc 036000291452").as_deref(),
            Some("valid UPC-A \u{2014} check digit 2")
        );
        assert_eq!(text("upc 03600029145").as_deref(), Some("036000291452"));
        assert_eq!(
            text("gtin 10614141000019").as_deref(),
            Some("valid GTIN-14 \u{2014} check digit 9")
        );
        assert_eq!(
            text("ean 4006381333932").as_deref(),
            Some("check digit wrong \u{2014} expected 1, not 2")
        );
        assert!(detail("ean 4006381333931")
            .is_some_and(|d| d.contains("not that the number was assigned")));
        for bad in [
            "ean",
            "ean 123456",
            "ean 40063813339a1",
            "upc 96385074",
            "gtin 123456789012345",
            "barcode 4006381333931",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn nosniff_reads_the_only_value_and_script_style_blocks() {
        assert_eq!(
            text("nosniff").as_deref(),
            Some("nosniff \u{2014} trust the declared Content-Type")
        );
        assert_eq!(
            text("x-content-type-options nosniff").as_deref(),
            Some("nosniff \u{2014} trust the declared Content-Type")
        );
        assert_eq!(
            text("x-content-type-options sniff").as_deref(),
            Some("not a defined value \u{2014} only nosniff does anything")
        );
        assert_eq!(
            text("nosniff script text/plain").as_deref(),
            Some("blocked \u{2014} a script needs a JavaScript MIME type (text/javascript), not text/plain")
        );
        assert_eq!(
            text("nosniff script text/javascript").as_deref(),
            Some("allowed \u{2014} text/javascript fits a script")
        );
        assert_eq!(
            text("nosniff style text/css").as_deref(),
            Some("allowed \u{2014} text/css fits a style")
        );
        assert_eq!(
            text("nosniff style text/html").as_deref(),
            Some("blocked \u{2014} a style needs exactly text/css, not text/html")
        );
        assert!(detail("nosniff").is_some_and(|d| d.contains("never sniffed toward HTML")));
        for bad in [
            "nosniff image image/png",
            "nosniff script javascript",
            "nosniff script text/plain extra",
            "x-content-type-options",
            "x-content-type-options nosniff extra",
            "sniff nosniff",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn luhn_checks_and_supplies_the_check_digit_without_echoing() {
        assert_eq!(
            text("luhn 79927398713").as_deref(),
            Some("passes Luhn \u{2014} 11 digits, check digit 3")
        );
        assert_eq!(
            text("luhn 4242 4242 4242 4242").as_deref(),
            Some("passes Luhn \u{2014} 16 digits, check digit 2")
        );
        assert_eq!(
            text("luhn 490154203237518").as_deref(),
            Some("passes Luhn \u{2014} 15 digits, check digit 8")
        );
        assert_eq!(
            text("luhn 79927398710").as_deref(),
            Some("fails Luhn \u{2014} the last digit should be 3")
        );
        assert_eq!(
            text("luhn digit 7992739871").as_deref(),
            Some("check digit 3")
        );
        assert_eq!(
            text("luhn 0000-0000").as_deref(),
            Some("passes the arithmetic \u{2014} all zeros, so no real number")
        );
        let answer = local_answer("luhn 4242 4242 4242 4242").expect("answer");
        assert!(!answer.text.contains("4242") && !answer.detail.contains("4242"));
        assert!(answer.detail.contains("never that the number exists"));
        for bad in [
            "luhn",
            "luhn 7",
            "luhn 7992739871a",
            "luhn digit",
            "luhn check 7992739871",
            "luhn 7992--7398713",
            "luhn +79927398713",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn issn_checks_mod11_and_supplies_the_check_character() {
        assert_eq!(
            text("issn 0378-5955").as_deref(),
            Some("valid ISSN \u{2014} check character 5")
        );
        assert!(detail("issn 0378-5955").is_some_and(|d| d.contains("never that it was assigned")));
        assert_eq!(
            text("eissn 1474-547x").as_deref(),
            Some("valid ISSN \u{2014} check character X")
        );
        assert_eq!(
            text("issn 03785954").as_deref(),
            Some("invalid ISSN \u{2014} the last character should be 5")
        );
        assert_eq!(
            text("issn digit 0378595").as_deref(),
            Some("check character 5")
        );
        assert_eq!(
            text("issn digit 1474547").as_deref(),
            Some("check character X")
        );
        for bad in [
            "issn",
            "issn 0378-595",
            "issn 0378-59555",
            "issn 037X-5955",
            "issn 0378-595A",
            "issn digit 037859",
            "issn 0378-5955 extra",
            "issn 0378--5955",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn orcid_checks_mod_11_2_and_supplies_the_check_character() {
        assert_eq!(
            text("orcid 0000-0002-1825-0097").as_deref(),
            Some("valid ORCID iD \u{2014} check character 7")
        );
        assert!(detail("orcid 0000-0002-1825-0097")
            .is_some_and(|d| d.contains("never that the iD was issued")));
        assert_eq!(
            text("orcid https://orcid.org/0000-0002-1694-233x").as_deref(),
            Some("valid ORCID iD \u{2014} check character X")
        );
        assert_eq!(
            text("orcid 0000000218250098").as_deref(),
            Some("invalid ORCID iD \u{2014} the last character should be 7")
        );
        assert_eq!(
            text("orcid digit 0000-0002-1825-009").as_deref(),
            Some("check character 7")
        );
        for bad in [
            "orcid",
            "orcid 0000-0002-1825-009",
            "orcid 0000-0002-1825-00977",
            "orcid 000X-0002-1825-0097",
            "orcid 0000-0002-1825-009A",
            "orcid digit 00000002182500",
            "orcid 0000-0002-1825-0097 extra",
            "orcid https://example.org/0000-0002-1825-0097",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn vin_checks_position_nine_without_echoing_the_number() {
        assert_eq!(
            text("vin 1HGCM82633A004352").as_deref(),
            Some("valid VIN \u{2014} check character 3")
        );
        assert_eq!(
            text("vin 1m8gdm9axkp042788").as_deref(),
            Some("valid VIN \u{2014} check character X")
        );
        assert_eq!(
            text("vin 1HGCM82643A004352").as_deref(),
            Some("check character mismatch \u{2014} position 9 should be 3")
        );
        assert_eq!(
            text("vin 1HGCM82633A00435I").as_deref(),
            Some("invalid VIN \u{2014} I is never used in one")
        );
        let answer = local_answer("vin 1HGCM82633A004352").expect("vin answers");
        assert!(!answer.text.contains("1HGCM") && !answer.detail.contains("1HGCM"));
        assert!(answer.detail.contains("optional in some other markets"));
        for bad in [
            "vin",
            "vin 1HGCM82633A00435",
            "vin 1HGCM82633A0043522",
            "vin 1HGCM82633A00435-",
            "vin 1HGCM82633A004352 extra",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn fetch_metadata_reads_site_mode_dest_and_user() {
        assert_eq!(
            text("sec-fetch-site cross-site").as_deref(),
            Some("cross-site \u{2014} a different site sent this request")
        );
        assert_eq!(
            text("sec-fetch-site none").as_deref(),
            Some("none \u{2014} the user asked directly, no page sent it")
        );
        assert_eq!(
            text("sec-fetch-mode no-cors").as_deref(),
            Some("no-cors \u{2014} sent cross-origin, response unreadable to the page")
        );
        assert_eq!(
            text("sec-fetch-dest empty").as_deref(),
            Some("empty \u{2014} a fetch/XHR call with no element behind it")
        );
        assert_eq!(
            text("sec-fetch-user ?1").as_deref(),
            Some("?1 \u{2014} the user activated this navigation")
        );
        assert_eq!(
            text("sec-fetch-user ?0").as_deref(),
            Some("?0 is never sent \u{2014} the header is absent instead")
        );
        assert_eq!(
            text("sec-fetch-site samehost").as_deref(),
            Some("not a defined value \u{2014} a server should ignore it")
        );
        let answer = local_answer("sec-fetch-site same-site").expect("answer");
        assert!(answer.detail.contains("cannot forge"));
        for bad in [
            "sec-fetch-site",
            "sec-fetch-dest banana",
            "sec-fetch-user 1",
            "sec-fetch-site cross-site extra",
            "sec-fetch-foo bar",
            "fetch-site cross-site",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn clear_site_data_reads_directives_and_the_unquoted_trap() {
        assert_eq!(
            text("clear-site-data \"cookies\"").as_deref(),
            Some("\"cookies\" \u{2014} clears every cookie for the registered domain and all subdomains, plus HTTP auth credentials")
        );
        assert_eq!(
            text("clear-site-data \"cache\", \"storage\"").as_deref(),
            Some("clears \"cache\" + \"storage\"")
        );
        assert_eq!(
            text("clear-site-data \"*\"").as_deref(),
            Some("\"*\" \u{2014} clears everything, including directive types added later \u{2014} not shorthand for the named list")
        );
        assert_eq!(
            text("clear-site-data \"banana\"").as_deref(),
            Some("not a defined directive \u{2014} it clears nothing")
        );
        let answer = local_answer("clear-site-data cookies").expect("answer");
        assert!(answer.detail.contains("fails parsing and clears nothing"));
        assert!(answer.detail.contains("HTTPS"));
        for bad in [
            "clear-site-data",
            "clear-site-data \"cookies\" extra!",
            "clear-site-data 123",
            "clear cookies",
            "clear-site-data \"cookies",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn vary_reads_cache_key_headers_and_the_origin_trap() {
        assert_eq!(
            text("vary Accept-Encoding").as_deref(),
            Some("Accept-Encoding \u{2014} separate cached copy per value")
        );
        assert_eq!(
            text("vary accept-encoding, origin").as_deref(),
            Some("separate cached copies per Accept-Encoding + Origin")
        );
        assert_eq!(
            text("vary *").as_deref(),
            Some("* \u{2014} never a cache match, revalidate every time")
        );
        assert_eq!(
            text("vary Origin origin").as_deref(),
            Some("Origin \u{2014} separate cached copy per value")
        );
        let answer = local_answer("vary Origin").expect("answer");
        assert!(answer.detail.contains("served to another"));
        assert!(answer.detail.contains("errors and 304s"));
        let cookie = local_answer("vary Cookie").expect("answer");
        assert!(cookie.detail.contains("Cache-Control: private"));
        for bad in [
            "vary",
            "vary Accept-Encoding=gzip",
            "vary Accept-Encoding:",
            "vary *, Origin",
            "vary Origin *",
            "vary 9lives",
            "vary Accept-Encoding extra?",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn xss_protection_reads_deprecated_values_and_the_sanitize_trap() {
        assert_eq!(
            text("x-xss-protection 0").as_deref(),
            Some("0 \u{2014} XSS filtering off (the modern setting)")
        );
        assert_eq!(
            text("X-XSS-Protection: 1; mode=block").as_deref(),
            Some("1; mode=block \u{2014} block rendering on reflected XSS (deprecated)")
        );
        assert_eq!(
            text("x-xss-protection 1").as_deref(),
            Some("1 \u{2014} sanitize on reflected XSS (deprecated)")
        );
        let report = local_answer("x-xss-protection 1; report=https://example.test/r?k=secret")
            .expect("answer");
        assert!(report.text.contains("sanitize and report"));
        assert!(!report.text.contains("secret") && !report.detail.contains("secret"));
        assert!(detail("x-xss-protection 1").is_some_and(|d| d.contains("risky form")));
        assert_eq!(
            text("x-xss-protection 2").as_deref(),
            Some("not a defined value \u{2014} no reliable filtering")
        );
        for bad in [
            "x-xss-protection",
            "x-xss-protection 1 mode=block",
            "x-xss-protection 1; report=",
            "x-xss-protection 1; report=ftp://x.test/r",
            "xss-protection 1",
            "x-xss-protection one two",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn dois_read_prefix_suffix_and_the_resolver_link() {
        assert_eq!(
            text("doi 10.1000/182").as_deref(),
            Some("https://doi.org/10.1000/182")
        );
        assert_eq!(
            text("doi doi:10.1038/nature14539").as_deref(),
            Some("https://doi.org/10.1038/nature14539")
        );
        assert_eq!(
            text("DOI https://doi.org/10.48550/arXiv.2501.01234").as_deref(),
            Some("https://doi.org/10.48550/arXiv.2501.01234")
        );
        // Only the first slash splits; old suffixes carry the rest.
        assert_eq!(
            text("doi 10.1002/(SICI)1097-0258(19980815/30)17:15/16<1753::AID-SIM977>3.0.CO;2-X")
                .as_deref(),
            Some("https://doi.org/10.1002/(SICI)1097-0258(19980815/30)17%3A15/16%3C1753%3A%3AAID-SIM977%3E3.0.CO;2-X")
        );
        assert!(detail("doi 10.1000/182").is_some_and(|d| d.contains("no check digit")));
        for bad in [
            "doi",
            "doi 10.1000",
            "doi 10.1000/",
            "doi 11.1000/182",
            "doi 10.123/abc",
            "doi 10.abcd/182",
            "doi 10.1000/182 extra",
            "doi https://example.test/10.1000/182",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn content_encoding_reads_codings_and_decode_order() {
        assert_eq!(
            text("content-encoding br").as_deref(),
            Some("br \u{2014} body is Brotli-compressed")
        );
        assert_eq!(
            text("Content-Encoding: deflate, gzip").as_deref(),
            Some("deflate, gzip \u{2014} decode gzip first, then deflate")
        );
        assert!(detail("content-encoding deflate").is_some_and(|d| d.contains("zlib wrapper")));
        assert!(detail("content-encoding identity").is_some_and(|d| d.contains("omit the header")));
        assert!(text("content-encoding utf-8").is_some_and(|t| t.contains("not a defined")));
        assert!(detail("content-encoding dcz").is_some_and(|d| d.contains("shared dictionary")));
        for bad in [
            "content-encoding",
            "content-encoding gzip br",
            "content-encoding gzip,",
            "content-encoding gzip;q=0.5",
            "content-encoding gzip, br, zstd, deflate, compress",
            "content-encoding *",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn content_disposition_reads_inline_attachment_and_form_parts() {
        assert_eq!(
            text("content-disposition attachment; filename=\"report.pdf\"").as_deref(),
            Some("attachment \u{2014} downloaded, saved as report.pdf")
        );
        assert_eq!(
            text("Content-Disposition: inline; filename=\"photo.jpg\"").as_deref(),
            Some("inline \u{2014} shown in the page; photo.jpg is only the Save-as suggestion")
        );
        assert_eq!(
            text("content-disposition attachment; filename*=UTF-8''caf%C3%A9.txt").as_deref(),
            Some("attachment \u{2014} downloaded, saved as caf\u{e9}.txt")
        );
        assert!(detail(
            "content-disposition attachment; filename=\"a.txt\"; filename*=UTF-8''b.txt"
        )
        .is_some_and(|d| d.contains("filename* wins")));
        assert!(
            detail("content-disposition attachment; filename=\"../secret.txt\"")
                .is_some_and(|d| d.contains("flatten them to underscores"))
        );
        assert_eq!(
            text("content-disposition form-data; name=\"upload\"; filename=\"a.txt\"").as_deref(),
            Some("form-data \u{2014} one multipart part, field upload, file a.txt")
        );
        assert!(text("content-disposition form-data; filename=\"a.txt\"")
            .is_some_and(|t| t.contains("must name its field")));
        assert!(text("content-disposition banana")
            .is_some_and(|t| t.contains("treat an unknown one as attachment")));
        for bad in [
            "content-disposition",
            "content-disposition attachment; filename=my file.txt",
            "content-disposition attachment; filename=\"unclosed",
            "content-disposition attachment; filename=a.txt; filename=b.txt",
            "content-disposition attachment; filename*=UTF-8''%zz.txt",
            "disposition attachment",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn ulids_read_their_timestamp_and_overflow() {
        assert_eq!(
            text("ulid 01ARZ3NDEKTSV4RRFFQ69G5FAV").as_deref(),
            Some("valid ULID \u{2014} created 2016-07-30 23:54:10.259 UTC")
        );
        assert_eq!(
            text("ulid 01arz3ndektsv4rrffq69g5fav").as_deref(),
            Some("valid ULID \u{2014} created 2016-07-30 23:54:10.259 UTC")
        );
        assert!(text("ulid 8ZZZZZZZZZZZZZZZZZZZZZZZZZ").is_some_and(|t| t.contains("0-7")));
        assert!(text("ulid 01ARZ3NDEKTSV4RRFFQ69G5FAU")
            .is_some_and(|t| t.contains("not in its alphabet")));
        assert!(
            detail("ulid 01ARZ3NDEKTSV4RRFFQ69G5FAV").is_some_and(|d| d.contains("no check digit"))
        );
        for bad in [
            "ulid",
            "ulid 01ARZ3NDEK",
            "ulid 01ARZ3NDEKTSV4RRFFQ69G5FAV extra",
            "ulid 01ARZ3NDEKTSV4RRFFQ69G5FA-",
            "ulid 01ARZ3NDEKTSV4RRFFQ69G5FAVV",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn snowflakes_read_offset_machine_sequence_and_epoch_date() {
        assert_eq!(
            text("snowflake 1888944671579078978").as_deref(),
            Some("450359504599 ms after its epoch \u{2014} machine 360, sequence 322")
        );
        assert_eq!(
            text("snowflake 1888944671579078978 epoch 1288834974657").as_deref(),
            Some("created 2025-02-10 13:34:39.256 UTC \u{2014} machine 360, sequence 322")
        );
        assert_eq!(
            text("snowflake 0 epoch 0").as_deref(),
            Some("created 1970-01-01 00:00:00.000 UTC \u{2014} machine 0, sequence 0")
        );
        assert!(detail("snowflake 1888944671579078978").is_some_and(|d| d.contains("never guess")));
        for bad in [
            "snowflake",
            "snowflake -1",
            "snowflake 01888944671579078978",
            "snowflake 9223372036854775808",
            "snowflake 1888944671579078978 epoch",
            "snowflake 1888944671579078978 epoch -1",
            "snowflake 1888944671579078978 extra",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn ksuids_read_their_second_and_the_nil_and_overflow_edges() {
        assert_eq!(
            text("ksuid 0ujtsYcgvSTl8PAuAdqWYSMnLOv").as_deref(),
            Some("valid KSUID \u{2014} created 2017-10-10 04:00:47.000 UTC")
        );
        assert_eq!(
            text("ksuid 000000000000000000000000000").as_deref(),
            Some("nil KSUID \u{2014} all zero, no creation time")
        );
        assert!(
            text("ksuid aWgEPTl1tmebfsQzFP4bxwgy80V").is_some_and(|t| t.starts_with("valid KSUID"))
        );
        assert_eq!(
            text("ksuid aWgEPTl1tmebfsQzFP4bxwgy80W").as_deref(),
            Some("not a KSUID \u{2014} past the 20-byte maximum")
        );
        assert!(detail("ksuid 0ujtsYcgvSTl8PAuAdqWYSMnLOv")
            .is_some_and(|d| d.contains("no check digit")));
        for bad in [
            "ksuid",
            "ksuid 0ujtsYcgvSTl8PAuAdqWYSMnLO",
            "ksuid 0ujtsYcgvSTl8PAuAdqWYSMnLOvv",
            "ksuid 0ujtsYcgvSTl8PAuAdqWYSMnLO-",
            "ksuid 0ujtsYcgvSTl8PAuAdqWYSMnLOv extra",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn objectids_read_their_second_counter_and_the_nil_and_time_only_edges() {
        assert_eq!(
            text("objectid 507f1f77bcf86cd799439011").as_deref(),
            Some("valid ObjectId \u{2014} created 2012-10-17 21:13:27.000 UTC, counter 4427793")
        );
        assert_eq!(
            text("objectid 507F1F77BCF86CD799439011"),
            text("objectid 507f1f77bcf86cd799439011")
        );
        assert_eq!(
            text("objectid 000000000000000000000000").as_deref(),
            Some("nil ObjectId \u{2014} all zero, no creation time")
        );
        assert!(detail("objectid 659200800000000000000000")
            .is_some_and(|d| d.contains("range queries")));
        assert!(detail("objectid 507f1f77bcf86cd799439011")
            .is_some_and(|d| d.contains("never a record count")));
        for bad in [
            "objectid",
            "objectid 507f1f77bcf86cd79943901",
            "objectid 507f1f77bcf86cd7994390111",
            "objectid 507f1f77bcf86cd79943901g",
            "objectid 507f1f77-bcf8-6cd7-9943-9011",
            "objectid 507f1f77bcf86cd799439011 extra",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn xids_read_their_second_process_and_counter() {
        assert_eq!(
            text("xid 9m4e2mr0ui3e8a215n4g").as_deref(),
            Some("valid XID \u{2014} created 2011-03-22 17:50:19.000 UTC, process 58408, counter 4271561")
        );
        assert_eq!(
            text("xid 00000000000000000000").as_deref(),
            Some("nil XID \u{2014} all zero, no creation time")
        );
        assert!(detail("xid 9m4e2mr0ui3e8a215n4g")
            .is_some_and(|d| d.contains("only be 0 or g") && d.contains("never a record count")));
        for bad in [
            "xid",
            "xid 9m4e2mr0ui3e8a215n4",
            "xid 9m4e2mr0ui3e8a215n4gg",
            "xid 9M4E2MR0UI3E8A215N4G",
            "xid 9m4e2mr0ui3e8a215n4w",
            "xid 9m4e2mr0ui3e8a215n4h",
            "xid 9m4e2mr0ui3e8a215n4g extra",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn nanoids_read_their_shape_and_bit_count() {
        assert_eq!(
            text("nanoid V1StGXR8_Z5jdHi6B-myT").as_deref(),
            Some("valid Nano ID shape \u{2014} 21 characters, 126 random bits at the default alphabet")
        );
        assert_eq!(
            text("nano-id IRFa-VaY2b").as_deref(),
            Some("possible custom-size Nano ID \u{2014} 10 characters, 60 random bits at the default alphabet")
        );
        assert!(detail("nanoid V1StGXR8_Z5jdHi6B-myT")
            .is_some_and(|d| d.contains("no creation time") && d.contains("no check digit")));
        for bad in [
            "nanoid",
            "nanoid abc",
            "nanoid V1StGXR8_Z5jdHi6B-myT extra",
            "nanoid V1StGXR8/Z5jdHi6B-myT",
            "nanoid V1StGXR8+Z5jdHi6B-myT",
            "nanoid V1StGXR8.Z5jdHi6B-myT",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn typeids_read_prefix_uuid_and_v7_time() {
        // Multibyte characters straddling a fixed byte split
        // are a search, never a panic (panic = abort).
        assert_eq!(text("uuid \u{e9}\u{e9}\u{e9}\u{e9}\u{e9}"), None);
        assert_eq!(text("typeid \u{e9}aaaaaaaaaaaaaaaaaaaaaaaaa"), None);
        assert_eq!(
            text("typeid user_01h2xcejqtf2nbrexx3vqjhp41").as_deref(),
            Some("valid TypeID (type \"user\") \u{2014} UUID 0188bac7-4afa-78aa-bc3b-bd1eef28d881, created 2023-06-14 16:40:03.066 UTC")
        );
        assert!(text("typeid 01h2xcejqtf2nbrexx3vqjhp41")
            .is_some_and(|t| t.contains("no type prefix") && t.contains("0188bac7")));
        assert!(text("typeid my_type_00000000000000000000000000")
            .is_some_and(|t| t.starts_with("nil TypeID (type \"my_type\")")));
        assert!(detail("typeid user_01h2xcejqtf2nbrexx3vqjhp41")
            .is_some_and(|d| d.contains("no check digit") && d.contains("at most 7")));
        for bad in [
            "typeid",
            "typeid user_01h2xcejqtf2nbrexx3vqjhp4",
            "typeid User_01h2xcejqtf2nbrexx3vqjhp41",
            "typeid user__01h2xcejqtf2nbrexx3vqjhp41",
            "typeid user_01h2xcejqtf2nbrexx3vqjhp4i",
            "typeid user_81h2xcejqtf2nbrexx3vqjhp41",
            "typeid user_01H2XCEJQTf2nbrexx3vqjhp41",
            "typeid user_01h2xcejqtf2nbrexx3vqjhp41 extra",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn cuids_read_their_timestamp_and_counter() {
        assert_eq!(
            text("cuid cloyw3v280016a1b209ixl62u").as_deref(),
            Some("valid CUID \u{2014} created 2023-11-14 22:13:20.000 UTC, counter 42")
        );
        assert!(text("cuid1 cloyw3v280016a1b209ixl62u").is_some());
        assert!(detail("cuid cloyw3v280016a1b209ixl62u")
            .is_some_and(|d| d.contains("no check digit") && d.contains("never a secret")));
        for bad in [
            "cuid",
            "cuid cloyw3v280016a1b209ixl62",
            "cuid dloyw3v280016a1b209ixl62u",
            "cuid cLOYW3V280016A1B209IXL62U",
            "cuid cloyw3v28-0016a1b209ixl62u",
            "cuid cloyw3v280016a1b209ixl62u extra",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn push_ids_read_their_millisecond_time() {
        assert_eq!(
            text("pushid -NjEtLV-abc123XYZ_09").as_deref(),
            Some("valid push id \u{2014} created 2023-11-14 22:13:20.000 UTC")
        );
        assert!(text("push-id -JhLeOlGIEjaIOFHR0xd").is_some());
        assert!(detail("pushid -NjEtLV-abc123XYZ_09").is_some_and(|d| {
            d.contains("72 bits of randomness")
                && d.contains("skewed clock")
                && d.contains("no check digit")
        }));
        for bad in [
            "pushid",
            "pushid -NjEtLV-abc123XYZ_0",
            "pushid -NjEtLV-abc123XYZ_099",
            "pushid -NjEtLV-abc123XYZ+09",
            "pushid -NjEtLV-abc123XYZ/09",
            "pushid -NjEtLV-abc123XYZ_09 extra",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn cuid2s_read_their_shape_and_keyspace() {
        assert_eq!(
            text("cuid2 tz4a98xxat96iws9zmbrgj3a").as_deref(),
            Some("valid CUID2 shape \u{2014} 24 characters, about 123.6 bits of keyspace, no time inside")
        );
        assert!(text("cuid2 ra3f3").is_some_and(|t| t.starts_with("possible custom-length CUID2")));
        assert!(detail("cuid2 tz4a98xxat96iws9zmbrgj3a").is_some_and(|d| {
            d.contains("hashed together")
                && d.contains("do not sort by age")
                && d.contains("no check digit")
        }));
        for bad in [
            "cuid2",
            "cuid2 1z4a98xxat96iws9zmbrgj3a",
            "cuid2 TZ4A98XXAT96IWS9ZMBRGJ3A",
            "cuid2 tz4a98xxat96iws9zmbrgj3-",
            "cuid2 tz4",
            "cuid2 tz4a98xxat96iws9zmbrgj3a extra",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn base58_encodes_decodes_and_checks_the_checksum() {
        assert_eq!(
            text("base58 encode Hello World!").as_deref(),
            Some("2NEpo7TZRRrLZSi2U")
        );
        assert_eq!(
            text("base58 decode 2NEpo7TZRRrLZSi2U").as_deref(),
            Some("Hello World!")
        );
        assert_eq!(
            text("base58check 1AGNa15ZQXAZUgFiqJ2i7Z2DPU2J6hW62i").as_deref(),
            Some("valid Base58Check \u{2014} 21-byte payload, first byte 0x00, checksum matches")
        );
        assert!(text("base58check 1AGNa15ZQXAZUgFiqJ2i7Z2DPU2J6hW62j")
            .is_some_and(|t| t.starts_with("checksum does not match")));
        assert!(text("base58check 1AGNa15ZQXAZUgFiqJ2i7Z2DPU2J6hW620")
            .is_some_and(|t| t.contains("0 is not in the alphabet")));
        assert!(
            detail("base58check 1AGNa15ZQXAZUgFiqJ2i7Z2DPU2J6hW62i").is_some_and(|d| {
                d.contains("look-alikes 0, O, I and l")
                    && d.contains("double SHA-256")
                    && d.contains("never echoed")
                    && !d.contains("1AGNa")
            })
        );
        for bad in [
            "base58",
            "base58 encode",
            "base58 decode 0OIl",
            "base58 decode 2NEpo7TZRRrLZSi2U extra",
            "base58check",
            "base58check 1111",
            "base58check 1AGNa15ZQXAZUgFiqJ2i7Z2DPU2J6hW62i extra",
            "base58check 1AGNa-5ZQXAZUgFiqJ2i7Z2DPU2J6hW62i",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn origin_agent_cluster_reads_both_booleans_and_the_undefined_value() {
        assert_eq!(
            text("origin-agent-cluster ?1").as_deref(),
            Some("origin-keyed agent cluster requested \u{2014} this origin alone, not the whole site")
        );
        assert!(text("origin-agent-cluster ?0")
            .is_some_and(|t| t.starts_with("site-keyed agent cluster requested")));
        assert!(
            text("origin-agent-cluster true").is_some_and(|t| t.starts_with("not a defined value"))
        );
        assert!(detail("origin-agent-cluster ?1").is_some_and(|d| {
            d.contains("document.domain")
                && d.contains("not a guarantee")
                && d.contains("first response")
        }));
        for bad in [
            "origin-agent-cluster",
            "origin-agent-cluster ?1 extra",
            "origin cluster ?1",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn dns_prefetch_control_reads_on_off_and_the_undefined_value() {
        assert_eq!(
            text("x-dns-prefetch-control off").as_deref(),
            Some("DNS prefetching disabled \u{2014} link hostnames are not resolved speculatively")
        );
        assert!(text("x-dns-prefetch-control ON")
            .is_some_and(|t| t.starts_with("DNS prefetching enabled")));
        assert!(text("x-dns-prefetch-control yes")
            .is_some_and(|t| t.starts_with("not a defined value")));
        assert!(detail("x-dns-prefetch-control off").is_some_and(|d| {
            d.contains("non-standard")
                && d.contains("leaks those domains")
                && d.contains("never a guarantee")
                && d.contains("later on is ignored")
        }));
        for bad in [
            "x-dns-prefetch-control",
            "x-dns-prefetch-control off extra",
            "x-dns-prefetch-control \"off\"",
            "x-dns-prefetch-control off; max-age=60",
            "dns-prefetch-control off",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn accept_ch_reads_entropy_classes_and_critical_retry() {
        assert_eq!(
            text("accept-ch Sec-CH-UA-Model, ECT").as_deref(),
            Some(
                "2 client hints requested \u{2014} 2 high-entropy (opt-in only), 0 low-entropy (sent by default)"
            )
        );
        assert!(text("accept-ch Sec-CH-UA, Save-Data")
            .is_some_and(|t| t.contains("0 high-entropy") && t.contains("2 low-entropy")));
        assert!(text("critical-ch Sec-CH-Prefers-Color-Scheme")
            .is_some_and(|t| t.contains("retries the navigation once")));
        assert!(text("accept-ch Sec-CH-UA-Model, Banana-Hint")
            .is_some_and(|t| t.contains("1 not a known hint name")));
        assert!(detail("accept-ch ECT").is_some_and(|d| {
            d.contains("first request still arrives without them")
                && d.contains("name it in vary")
                && d.contains("disclosure for nothing")
        }));
        for bad in [
            "accept-ch",
            "accept-ch Sec-CH-UA-Model,",
            "accept-ch Sec-CH-UA-Model ECT",
            "accept-ch \"ECT\"",
            "accept-ch ECT; RTT",
            "accept-ch ECT, ect",
            "critical-ch =ECT",
            "accept-ch 9ECT",
        ] {
            assert!(text(bad).is_none(), "{bad} must stay a search");
        }
    }

    #[test]
    fn cross_domain_policies_read_each_value_and_the_case_trap() {
        assert_eq!(
            text("x-permitted-cross-domain-policies none").as_deref(),
            Some("no cross-domain policy file is honored \u{2014} not even the master file")
        );
        assert!(text("x-permitted-cross-domain-policies master-only")
            .is_some_and(|t| t.starts_with("only the master")));
        assert!(text("x-permitted-cross-domain-policies by-content-type")
            .is_some_and(|t| t.contains("text/x-cross-domain-policy")));
        assert!(text("x-permitted-cross-domain-policies by-ftp-filename")
            .is_some_and(|t| t.contains("FTP only")));
        assert!(
            text("x-permitted-cross-domain-policies all").is_some_and(|t| t.contains("permissive"))
        );
        assert!(text("x-permitted-cross-domain-policies none-this-response")
            .is_some_and(|t| t.contains("not to be a policy file")));
        assert!(text("x-permitted-cross-domain-policies None")
            .is_some_and(|t| t.starts_with("not recognized")));
        assert!(text("x-permitted-cross-domain-policies banana")
            .is_some_and(|t| t.starts_with("not a defined value")));
        assert!(
            detail("x-permitted-cross-domain-policies none").is_some_and(|d| {
                d.contains("does nothing for ordinary web pages")
                    && d.contains("malformed none protects nothing")
                    && d.contains("none is the common hardening value")
            })
        );
        for bad in [
            "x-permitted-cross-domain-policies",
            "x-permitted-cross-domain-policies none extra",
            "x-permitted-cross-domain-policies \"none\"",
            "x-permitted-cross-domain-policies none;",
            "x-permitted-cross-domain-policies none,all",
            "permitted-cross-domain-policies none",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn timing_allow_origin_reads_wildcard_named_and_null_origins() {
        assert_eq!(
            text("timing-allow-origin *").as_deref(),
            Some("any origin may see this resource's detailed timing")
        );
        assert_eq!(
            text("timing-allow-origin https://app.example.com").as_deref(),
            Some("1 named origin may see this resource's detailed timing")
        );
        assert!(
            text("timing-allow-origin https://app.example.com, http://localhost:3000")
                .is_some_and(|t| t.starts_with("2 named origins"))
        );
        assert!(
            detail("timing-allow-origin https://app.example.com, http://localhost:3000")
                .is_some_and(|d| d.contains("scheme must match")
                    && d.contains("independent of CORS")
                    && !d.contains("app.example.com"))
        );
        assert!(text("timing-allow-origin null").is_some_and(|t| t.contains("opaque-origin")));
        assert!(detail("timing-allow-origin *, https://app.example.com")
            .is_some_and(|d| d.contains("adds nothing")));
        for bad in [
            "timing-allow-origin",
            "timing-allow-origin https://app.example.com/path",
            "timing-allow-origin https://*.example.com",
            "timing-allow-origin app.example.com",
            "timing-allow-origin https://app.example.com,",
            "timing-allow-origin https://app.example.com https://b.example.com",
            "timing-allow-origin https://app.example.com, https://APP.example.com",
            "timing-allow-origin https://app.example.com:99999",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn integrity_policy_reads_destinations_sources_and_report_only() {
        assert_eq!(
            text("integrity-policy blocked-destinations=(script), endpoints=(integrity-endpoint)")
                .as_deref(),
            Some("scripts without integrity metadata are blocked \u{2014} violations reported to endpoint \"integrity-endpoint\"")
        );
        assert!(text("integrity-policy blocked-destinations=(script style)")
            .is_some_and(|t| t.starts_with("scripts and stylesheets")));
        assert!(
            text("integrity-policy-report-only blocked-destinations=(script)")
                .is_some_and(|t| t.contains("still load") && t.contains("nothing is sent"))
        );
        assert!(
            text("integrity-policy blocked-destinations=(script), sources=(header)")
                .is_some_and(|t| t.contains("switched off"))
        );
        assert!(text("integrity-policy blocked-destinations=(image)")
            .is_some_and(|t| t.contains("nothing is blocked")));
        assert!(detail("integrity-policy blocked-destinations=(script)")
            .is_some_and(|d| d.contains("crossorigin") && d.contains("report-only first")));
        for bad in [
            "integrity-policy",
            "integrity-policy blocked-destinations=script",
            "integrity-policy blocked-destinations=(\"script\")",
            "integrity-policy blocked-destinations=(script), blocked-destinations=(style)",
            "integrity-policy blocked-destinations=(script script)",
            "integrity-policy blocked-destinations=(Script)",
            "integrity-policy blocked-destinations=(script), endpoints=(a),",
            "integrity-policy blocked-destinations=(script) extra",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn reporting_endpoints_read_names_default_and_the_insecure_trap() {
        assert_eq!(
            text("reporting-endpoints csp-endpoint=\"https://example.com/csp-reports\"")
                .as_deref(),
            Some("endpoint \"csp-endpoint\" \u{2014} named by a policy to receive its reports, reports POSTed to its HTTPS address (not shown)")
        );
        assert!(text(
            "reporting-endpoints default=\"https://example.com/reports\", coop=\"/coop-reports\""
        )
        .is_some_and(|t| t.contains("fallback for deprecation")
            && t.contains("resolved against this page's origin")
            && !t.contains("example.com")));
        assert!(
            text("reporting-endpoints csp=\"http://example.com/reports\"")
                .is_some_and(|t| t.contains("ignored \u{2014} only a secure"))
        );
        assert!(
            text("reporting-endpoints CSP=\"https://example.com/reports\"")
                .is_some_and(|t| t.contains("names must be lowercase"))
        );
        assert!(text("reporting-endpoints csp=https://example.com/reports")
            .is_some_and(|t| t.contains("must be quoted")));
        assert!(
            detail("reporting-endpoints csp=\"https://example.com/reports\"; weight=2")
                .is_some_and(|d| d.contains("parameters after an endpoint are undefined")
                    && d.contains("declaring an endpoint sends nothing")
                    && !d.contains("example.com"))
        );
        for bad in [
            "reporting-endpoints",
            "reporting-endpoints csp",
            "reporting-endpoints csp=\"https://example.com/reports",
            "reporting-endpoints csp=\"\"",
            "reporting-endpoints 1csp=\"https://example.com/reports\"",
            "reporting-endpoints csp=\"https://a.example/r\", csp=\"https://b.example/r\"",
            "reporting-endpoints csp=\"https://example.com/reports\",",
            "reporting-endpoints csp=\"https://example.com/reports\" extra",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn authorization_reads_basic_bearer_digest_and_negotiate_without_echoing() {
        assert_eq!(
            text("authorization Basic YWxhZGRpbjpvcGVuc2VzYW1l").as_deref(),
            Some("Basic credentials \u{2014} base64 username:password, not encryption")
        );
        assert!(detail("authorization Basic YWxhZGRpbjpvcGVuc2VzYW1l")
            .is_some_and(|d| !d.contains("aladdin") && !d.contains("opensesame")));
        assert_eq!(
            text("authorization Basic dXNlcg==").as_deref(),
            Some("broken Basic credential \u{2014} no colon inside")
        );
        let bearer = ["authorization Bearer ", "abc123", ".DEF-456_ghi~"].concat();
        assert_eq!(
            text(&bearer).as_deref(),
            Some("Bearer <redacted> \u{2014} whoever holds it is authorized")
        );
        let jwt_bearer = ["authorization Bearer ", "aaa.bbb.ccc"].concat();
        assert!(text(&jwt_bearer).is_some_and(|t| t.contains("JWT-shaped")));
        let proxy_bearer = ["proxy-authorization Bearer ", "abc123"].concat();
        assert!(detail(&proxy_bearer).is_some_and(|d| d.contains("go to the proxy")));
        let digest = "authorization Digest username=\"ada\", realm=\"Dev\", nonce=\"abc123\", uri=\"/private?x=1\", response=\"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\", algorithm=SHA-256, qop=auth, nc=00000001, cnonce=\"xyz\"";
        assert_eq!(
            text(digest).as_deref(),
            Some("Digest response \u{2014} SHA-256, qop=auth, password itself never sent")
        );
        assert!(detail(digest).is_some_and(|d| !d.contains("ada") && !d.contains("/private")));
        assert!(text("authorization Digest username=\"ada\", realm=\"Dev\"")
            .is_some_and(|t| t.contains("missing nonce, uri, response")));
        assert!(text("authorization Negotiate TlRMTVNTUAABAAAAB4IIog==")
            .is_some_and(|t| t.contains("token not shown")));
        for bad in [
            "authorization",
            "authorization Token abc123",
            "authorization Bearer <redacted> extra",
            "authorization Digest username=\"ada\", username=\"bob\"",
            "authorization Digest username=\"ada",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
        let bearer_extra = ["authorization Bearer ", "abc123", " extra"].concat();
        assert_eq!(text(&bearer_extra), None);
        let bearer_bad = ["authorization Bearer ", "abc*123"].concat();
        assert_eq!(text(&bearer_bad), None);
    }

    #[test]
    fn alt_svc_reads_alternatives_clear_and_the_default_lifetime() {
        assert_eq!(
            text("alt-svc h3=\":443\"; ma=86400").as_deref(),
            Some("HTTP/3 alternative on same host, port 443 \u{2014} remembered 1 day")
        );
        assert_eq!(
            text("alt-svc h2=\"alt.example.com:8443\"; persist=1").as_deref(),
            Some("HTTP/2 alternative on alt.example.com port 8443 \u{2014} remembered 1 day (the default), kept across network changes")
        );
        assert_eq!(
            text("alt-svc clear").as_deref(),
            Some("forget every stored alternative service for this origin")
        );
        assert_eq!(
            text("alt-svc h3=\":443\"; ma=0").as_deref(),
            Some("HTTP/3 alternative on same host, port 443 \u{2014} expires at once, so it is not used")
        );
        assert!(
            text("alt-svc h3-25=\":443\"; ma=3600, h2=\":443\"; ma=3600").is_some_and(|t| t
                .starts_with("draft HTTP/3 (h3-25)")
                && t.contains("; then HTTP/2"))
        );
        assert!(detail("alt-svc h3=\":443\"; persist=0")
            .is_some_and(|d| d.contains("persist value other than 1 is ignored")));
        for bad in [
            "alt-svc",
            "alt-svc h3=:443",
            "alt-svc h3=\"example.com\"",
            "alt-svc h3=\":0\"",
            "alt-svc h3=\":70000\"",
            "alt-svc h3=\":443\"; ma=-5",
            "alt-svc h3=\":443\"; ma=5; ma=6",
            "alt-svc clear, h3=\":443\"",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn www_authenticate_reads_basic_bearer_digest_and_negotiate() {
        assert_eq!(
            text("www-authenticate Basic realm=\"Dev\", charset=\"UTF-8\"").as_deref(),
            Some("Basic challenge for realm \"Dev\" \u{2014} send username and password, base64-encoded")
        );
        assert_eq!(
            text("www-authenticate basic charset=\"latin1\", realm=\"Dev\"").as_deref(),
            Some("Basic challenge for realm \"Dev\" \u{2014} charset is not UTF-8, the only defined value")
        );
        assert_eq!(
            text("www-authenticate Basic").as_deref(),
            Some("broken Basic challenge \u{2014} realm is mandatory")
        );
        assert_eq!(
            text("www-authenticate Bearer realm=\"api\", error=\"invalid_token\"").as_deref(),
            Some("Bearer challenge \u{2014} the token was rejected (invalid_token)")
        );
        assert_eq!(
            text("www-authenticate Bearer scope=\"read write\"").as_deref(),
            Some("Bearer challenge \u{2014} send an access token with scope \"read write\"")
        );
        let digest = "www-authenticate Digest realm=\"admin\", nonce=\"secret-nonce\", qop=\"auth, auth-int\", algorithm=SHA-256, opaque=\"secret-opaque\", stale=true";
        assert_eq!(
            text(digest).as_deref(),
            Some("Digest challenge for realm \"admin\" \u{2014} SHA-256 with qop auth + auth-int, nonce stale so retry the same password")
        );
        assert!(detail(digest).is_some_and(|d| !d.contains("secret")));
        assert_eq!(
            text("www-authenticate Digest realm=\"admin\"").as_deref(),
            Some("broken Digest challenge \u{2014} missing nonce, qop")
        );
        assert_eq!(
            text("www-authenticate Negotiate TlRMTVNTUAAB").as_deref(),
            Some("Negotiate challenge \u{2014} integrated system sign-in, token not shown")
        );
        assert!(detail("www-authenticate Basic realm=\"Dev\"")
            .is_some_and(|d| d.contains("not encryption")));
        for bad in [
            "www-authenticate",
            "www-authenticate Basic realm=\"Dev",
            "www-authenticate Basic realm=\"a\", realm=\"b\"",
            "www-authenticate Basic dXNlcjpwYXNz",
            "www-authenticate Bearer error invalid_token",
            "www-authenticate Digest realm=\"a\", nonce=",
            "www-authenticate Negotiate realm=\"a\"",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn coords_read_decimal_pair_as_dms() {
        assert_eq!(
            text("coords 40.75, -73.985656").as_deref(),
            Some("40\u{b0} 45\u{2032} 00.00\u{2033} N, 73\u{b0} 59\u{2032} 08.36\u{2033} W")
        );
        assert_eq!(
            text("coords -33.8688 151.2093").as_deref(),
            Some("33\u{b0} 52\u{2032} 07.68\u{2033} S, 151\u{b0} 12\u{2032} 33.48\u{2033} E")
        );
        // Rounding carry: 59.9999 seconds becomes the next minute.
        assert_eq!(
            text("coords 12.9999999, 0").as_deref(),
            Some("13\u{b0} 00\u{2032} 00.00\u{2033} N, 0\u{b0} 00\u{2032} 00.00\u{2033} E")
        );
        assert!(detail("coords 40.75, -73.985656").is_some_and(|d| d.contains("latitude first")));
        for bad in [
            "coords",
            "coords 40.75",
            "coords 91, 0",
            "coords 0, 181",
            "coords 40.75, -73.98 extra",
            "coords 1e2, 0",
            "coords +40.75, 0",
            "coords 040.75, 0",
            "coords 40., 0",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn referrer_policies_read_the_three_cases() {
        assert_eq!(
            text("referrer strict-origin-when-cross-origin").as_deref(),
            Some("strict-origin-when-cross-origin \u{2014} same origin: full URL \u{b7} cross origin: origin only \u{b7} HTTPS to HTTP: nothing")
        );
        assert!(detail("referrer strict-origin-when-cross-origin")
            .is_some_and(|d| d.contains("the browser default")));
        assert_eq!(
            text("referrer-policy unsafe-url"),
            text("REFERRER Unsafe-URL")
        );
        assert!(detail("referrer unsafe-url").is_some_and(|d| d.contains("never a good value")));
        assert!(detail("referrer no-referrer").is_some_and(|d| d.contains("fragment never rides")));
        for bad in [
            "referrer",
            "referrer strict-origin-when-crossorigin",
            "referrer origin, same-origin",
            "referrer same-origin extra",
            "referrerpolicy same-origin",
            "referer same-origin",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn hsts_directives_read_meaning_and_traps() {
        assert_eq!(
            text("hsts max-age=31536000").as_deref(),
            Some("max-age=31536000 \u{2014} 365 days")
        );
        assert!(detail("hsts max-age=0").is_some_and(|d| d.contains("deletes the learned policy")));
        assert!(detail("hsts max-age=300").is_some_and(|d| d.contains("raise it in stages")));
        assert_eq!(
            text("strict-transport-security includeSubDomains"),
            text("HSTS includesubdomains")
        );
        assert!(detail("hsts preload").is_some_and(|d| d.contains("close to permanent")));
        for bad in [
            "hsts",
            "hsts max-age=-1",
            "hsts max-age=0300",
            "hsts preload=true",
            "hsts includeSubDomains; preload",
            "hsts unknown",
            "hsts max-age=300 extra",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
        assert!(text("hsts max-age").is_some());
    }

    #[test]
    fn permissions_policy_features_read_allowlists() {
        assert_eq!(
            text("permissions camera").as_deref(),
            Some("camera \u{2014} controls video capture")
        );
        assert_eq!(
            text("permissions camera=()").as_deref(),
            Some("camera=() \u{2014} off for every origin, this page included")
        );
        assert_eq!(
            text("permissions-policy geolocation=(self)").as_deref(),
            Some("geolocation=(self) \u{2014} your own origin only")
        );
        assert!(detail("permissions camera=*")
            .is_some_and(|d| d.contains("still prompt") && d.contains("allow attribute")));
        assert!(detail("permissions unload").is_some_and(|d| d.contains("non-standard")));
        for bad in [
            "permissions",
            "permissions camera=none",
            "permissions camera='self'",
            "permissions camera=(self \"https://example.com\")",
            "permissions camera=(),microphone=()",
            "permissions unknown-feature",
            "permissions camera extra",
            "permissions camera=",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn css_lengths_read_against_root_and_fixed_units() {
        assert_eq!(text("css 24px").as_deref(), Some("1.5rem"));
        assert_eq!(text("css 1.5rem").as_deref(), Some("24px"));
        assert_eq!(text("css 1.5rem root 10").as_deref(), Some("15px"));
        assert_eq!(text("css 24px root 10px").as_deref(), Some("2.4rem"));
        assert_eq!(text("css 12pt").as_deref(), Some("16px"));
        assert_eq!(text("css 1in").as_deref(), Some("96px"));
        assert_eq!(text("css 2.54cm").as_deref(), Some("96px"));
        assert_eq!(text("css -8px").as_deref(), Some("-0.5rem"));
        assert!(detail("css 24px").is_some_and(|d| d.contains("18pt") && d.contains("16px root")));
        for bad in [
            "css",
            "css 24 px",
            "css 1.2em",
            "css 50%",
            "css 5vw",
            "css 24px root 0",
            "css 24px root 201",
            "css 24px extra",
            "css 1e2px",
            "css 24.",
            "css px",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn windows_error_codes_read_by_number_name_and_hresult() {
        assert_eq!(
            text("winerr 32").as_deref(),
            Some("32 ERROR_SHARING_VIOLATION")
        );
        assert!(detail("winerr 32").is_some_and(|d| d.contains("in use by another process")));
        assert_eq!(
            text("winerr ERROR_ACCESS_DENIED").as_deref(),
            Some("5 ERROR_ACCESS_DENIED")
        );
        assert_eq!(
            text("winerr access_denied").as_deref(),
            Some("5 ERROR_ACCESS_DENIED")
        );
        assert_eq!(
            text("winerr 0x20").as_deref(),
            Some("32 ERROR_SHARING_VIOLATION")
        );
        // HRESULT wraps: hex and the negative decimal logs print.
        assert_eq!(
            text("winerr 0x80070005").as_deref(),
            Some("5 ERROR_ACCESS_DENIED")
        );
        assert_eq!(
            text("winerr -2147024891").as_deref(),
            Some("5 ERROR_ACCESS_DENIED")
        );
        assert_eq!(text("winerr 10048").as_deref(), Some("10048 WSAEADDRINUSE"));
        assert_eq!(text("winerr 1223").as_deref(), Some("1223 ERROR_CANCELLED"));
        for bad in [
            "winerr",
            "winerr 9999",
            "winerr 032",
            "winerr -5",
            "winerr 0x",
            "winerr ERROR_NOPE",
            "winerr 32 now",
            "winerr 1.5",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn glob_patterns_match_per_name_part() {
        assert_eq!(text("glob *.rs main.rs").as_deref(), Some("matches"));
        // * never crosses a folder boundary; ** does, even zero parts.
        assert_eq!(
            text("glob *.rs src/main.rs").as_deref(),
            Some("does not match")
        );
        assert_eq!(text("glob **/*.rs src/main.rs").as_deref(), Some("matches"));
        assert_eq!(text("glob **/*.rs main.rs").as_deref(), Some("matches"));
        assert_eq!(
            text("glob src/*.rs src/main.rs").as_deref(),
            Some("matches")
        );
        // ? is exactly one character; classes and ranges pick one.
        assert_eq!(
            text("glob log-??.txt log-07.txt").as_deref(),
            Some("matches")
        );
        assert_eq!(
            text("glob log-??.txt log-7.txt").as_deref(),
            Some("does not match")
        );
        assert_eq!(
            text("glob img[0-9].png img5.png").as_deref(),
            Some("matches")
        );
        assert_eq!(
            text("glob [!0-9]* 9lives").as_deref(),
            Some("does not match")
        );
        assert_eq!(text("glob [a-c]x bx").as_deref(), Some("matches"));
        // A leading dot must be matched explicitly.
        assert_eq!(text("glob * .gitignore").as_deref(), Some("does not match"));
        assert_eq!(text("glob .* .gitignore").as_deref(), Some("matches"));
        assert!(detail("glob *.rs main.rs").is_some_and(|d| d.contains("never cross /")));
        for bad in [
            "glob *.rs",
            "glob foo.txt foo.txt",
            "glob [a- x",
            "glob [z-a]x bx",
            "glob *.rs a b",
            "glob {a,b}.txt a.txt",
            "glob **.rs x.rs",
            "glob [[:alpha:]]x bx",
            "globs *.rs main.rs",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn contrast_pairs_read_ratio_and_verdict() {
        let a = local_answer("contrast #000000 #ffffff").expect("contrast answers");
        assert_eq!(a.text, "21.00:1");
        assert!(a.detail.ends_with("passes AAA text"), "{}", a.detail);
        // Order does not matter, short hex and `on` read too.
        assert_eq!(text("contrast #fff on #000").as_deref(), Some("21.00:1"));
        assert_eq!(text("CONTRAST #ffffff #ffffff").as_deref(), Some("1.00:1"));
        // The classic boundary pair: one step of gray crosses AA.
        let pass = local_answer("contrast #767676 #ffffff").expect("answers");
        assert_eq!(pass.text, "4.54:1");
        assert!(pass.detail.contains("passes AA text"), "{}", pass.detail);
        let fail = local_answer("contrast #777777 #ffffff").expect("answers");
        assert_eq!(fail.text, "4.48:1");
        assert!(
            fail.detail.contains("AA large text only"),
            "{}",
            fail.detail
        );
        for bad in [
            "contrast #fff",
            "contrast #fff #000 extra",
            "contrast #ffffff80 #000000",
            "contrast red white",
            "contrast #ggg #fff",
            "#000000 #ffffff",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn http_status_reads_by_number_and_name() {
        let a = local_answer("http 404").expect("http answers");
        assert_eq!(a.text, "404 Not Found");
        assert!(a.detail.contains("client error"), "{}", a.detail);
        assert_eq!(text("status 429").as_deref(), Some("429 Too Many Requests"));
        assert_eq!(
            text("HTTP status 503").as_deref(),
            Some("503 Service Unavailable")
        );
        // By name, punctuation and case aside.
        assert_eq!(text("http not found").as_deref(), Some("404 Not Found"));
        assert_eq!(
            text("http I'm a teapot").as_deref(),
            Some("418 I'm a teapot")
        );
        // Unrecognized in-range: class only, no invented name.
        let unknown = local_answer("http 471").expect("class reads");
        assert_eq!(unknown.text, "471 Unrecognized");
        assert!(
            unknown.detail.contains("treat it as 400"),
            "{}",
            unknown.detail
        );
        for bad in [
            "http 99",
            "http 600",
            "http 404 extra",
            "http banana",
            "http",
            "404",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn ports_read_by_number_and_name() {
        let a = local_answer("port 443").expect("port answers");
        assert_eq!(a.text, "443 HTTPS");
        assert!(a.detail.contains("system port"), "{}", a.detail);
        assert_eq!(text("port https").as_deref(), Some("443 HTTPS"));
        assert_eq!(text("PORT 22").as_deref(), Some("22 SSH"));
        assert_eq!(text("port postgresql").as_deref(), Some("5432 PostgreSQL"));
        // Outside the short list: range only, no invented service.
        let dev = local_answer("port 3000").expect("range reads");
        assert!(dev.text.starts_with("3000 (user port"), "{}", dev.text);
        assert!(dev.detail.contains("short list"), "{}", dev.detail);
        let dynp = local_answer("port 60000").expect("range reads");
        assert!(dynp.text.contains("never assigned"), "{}", dynp.text);
        for bad in [
            "port 65536",
            "port 0443",
            "port 443 extra",
            "port banana",
            "port",
            "443",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn aspect_ratios_reduce_and_scale() {
        let a = local_answer("aspect 1920x1080").expect("aspect answers");
        assert_eq!(a.text, "16:9");
        assert!(a.detail.contains("1.7778:1"), "{}", a.detail);
        assert!(a.detail.contains("landscape"), "{}", a.detail);
        assert_eq!(text("ratio 1080x1920").as_deref(), Some("9:16"));
        assert_eq!(text("aspect-ratio 32:18").as_deref(), Some("16:9"));
        assert_eq!(text("aspect 1000 x 1000").as_deref(), Some("1:1"));
        assert_eq!(text("ASPECT 2560×1440").as_deref(), Some("16:9"));
        // One known side scales to the full size, both ways.
        assert_eq!(
            text("aspect 16:9 width 1280").as_deref(),
            Some("1280\u{d7}720")
        );
        assert_eq!(
            text("aspect 9:16 height 1920").as_deref(),
            Some("1080\u{d7}1920")
        );
        // A side that is not whole rounds, and says so.
        let r = local_answer("aspect 16:9 width 1000").expect("rounds");
        assert_eq!(r.text, "1000\u{d7}563");
        assert!(r.detail.contains("rounded"), "{}", r.detail);
        for bad in [
            "aspect 0x1080",
            "aspect 1920x0",
            "aspect -1920x1080",
            "aspect 1920.5x1080",
            "aspect 1920x1080 extra",
            "aspect 16:9 width 0",
            "aspect 16:9 depth 100",
            "aspect banana",
            "aspect",
            "1920x1080",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn semver_reads_parts_and_compares_precedence() {
        let a = local_answer("semver 1.2.3-beta.1+build.5").expect("semver answers");
        assert_eq!(a.text, "major 1, minor 2, patch 3");
        assert!(a.detail.contains("prerelease beta.1"), "{}", a.detail);
        assert!(a.detail.contains("build build.5"), "{}", a.detail);
        let z = local_answer("semver v0.44.0").expect("0.x answers");
        assert_eq!(z.text, "major 0, minor 44, patch 0");
        assert!(z.detail.contains("0.x"), "{}", z.detail);
        // Precedence: numeric core, prerelease before release,
        // the spec's own ordering chain, build ignored.
        assert_eq!(
            text("semver 1.9.0 1.10.0").as_deref(),
            Some("1.10.0 is newer")
        );
        assert_eq!(
            text("semver 1.0.0-alpha vs 1.0.0").as_deref(),
            Some("1.0.0 is newer")
        );
        assert_eq!(
            text("semver 1.0.0-beta.2 1.0.0-beta.11").as_deref(),
            Some("1.0.0-beta.11 is newer")
        );
        assert_eq!(
            text("semver 1.0.0-alpha.1 1.0.0-alpha.beta").as_deref(),
            Some("1.0.0-alpha.beta is newer")
        );
        assert_eq!(
            text("semver 1.0.0+001 1.0.0+20130313144700").as_deref(),
            Some("same precedence")
        );
        // Ranges read as explicit bounds; caret narrows on 0.x.
        for (query, want) in [
            ("semver ^1.2.3", ">=1.2.3 <2.0.0"),
            ("semver ^0.2.3", ">=0.2.3 <0.3.0"),
            ("semver ^0.0.3", ">=0.0.3 <0.0.4"),
            ("semver ^1.2", ">=1.2.0 <2.0.0"),
            ("semver ^0", ">=0.0.0 <1.0.0"),
            ("semver ~1.2.3", ">=1.2.3 <1.3.0"),
            ("semver ~1", ">=1.0.0 <2.0.0"),
            ("semver 1.2.x", ">=1.2.0 <1.3.0"),
            ("semver 1.x", ">=1.0.0 <2.0.0"),
            ("semver *", "any version"),
            ("semver >=1.2.3", ">=1.2.3"),
            ("semver =1.2.3", "exactly 1.2.3"),
            ("semver ^1.2.3-beta.1", ">=1.2.3-beta.1 <2.0.0"),
            ("semver ^9.9.9", ">=9.9.9 <10.0.0"),
        ] {
            assert_eq!(text(query).as_deref(), Some(want), "{query}");
        }
        let r = local_answer("semver ^1.2.3").expect("range answers");
        assert!(r.detail.contains("prereleases excluded"), "{}", r.detail);
        for bad in [
            "semver ^01.2.3",
            "semver ^1.2.3+build",
            "semver >=1.2",
            "semver ^banana",
            "semver 1.x.3",
            "semver ^",
            "semver 01.2.3",
            "semver 1.2",
            "semver 1.2.3.4",
            "semver 1.2.3-01",
            "semver 1.2.3-alpha..1",
            "semver 1.2.3+",
            "semver 1.2.3 - 1.2.4",
            "semver banana",
            "semver",
            "1.2.3",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn durations_read_both_ways() {
        let a = local_answer("duration 3661").expect("duration answers");
        assert_eq!(a.text, "1:01:01");
        assert!(a.detail.contains("1h 1m 1s"), "{}", a.detail);
        assert!(a.detail.contains("PT1H1M1S"), "{}", a.detail);
        assert_eq!(text("duration 90").as_deref(), Some("1:30"));
        assert_eq!(text("duration 0").as_deref(), Some("0:00"));
        // Clock, unit and ISO forms answer in seconds; values
        // past a unit's natural range normalize (PT90M).
        assert_eq!(text("duration 1:01:01").as_deref(), Some("3661 seconds"));
        assert_eq!(text("duration 90:30").as_deref(), Some("5430 seconds"));
        assert_eq!(text("duration 1h30m").as_deref(), Some("5400 seconds"));
        assert_eq!(text("duration 1h 30m 5s").as_deref(), Some("5405 seconds"));
        assert_eq!(text("duration PT90M").as_deref(), Some("5400 seconds"));
        assert_eq!(text("duration P1DT2H").as_deref(), Some("93600 seconds"));
        assert_eq!(text("duration 1s").as_deref(), Some("1 second"));
        let z = local_answer("duration P2D").expect("days answer");
        assert!(z.detail.contains("P2D"), "{}", z.detail);
        for bad in [
            "duration",
            "duration -5",
            "duration 1.5h",
            "duration 1:75",
            "duration 1:5",
            "duration 1:02:03:04",
            "duration PT",
            "duration P",
            "duration P1M",
            "duration P1W",
            "duration PT1S30M",
            "duration 30m1h",
            "duration 1h1h",
            "duration 99999999999",
            "duration banana",
            "3661",
            "PT1H30M",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn roman_numerals_read_both_ways() {
        assert_eq!(text("roman 2026").as_deref(), Some("MMXXVI"));
        assert_eq!(text("roman MMXXVI").as_deref(), Some("2026"));
        assert_eq!(text("roman 49").as_deref(), Some("XLIX"));
        assert_eq!(text("roman mcmxcix").as_deref(), Some("1999"));
        assert_eq!(text("roman 3999").as_deref(), Some("MMMCMXCIX"));
        assert_eq!(text("roman 1").as_deref(), Some("I"));
        for bad in [
            "roman",
            "roman 0",
            "roman 4000",
            "roman 007",
            "roman IIII",
            "roman IL",
            "roman VV",
            "roman IXIX",
            "roman IC",
            "roman MMMM",
            "roman 2026 extra",
            "roman -5",
            "MMXXVI",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn text_counts_words_and_each_unit() {
        assert_eq!(
            text("count hello world").as_deref(),
            Some("2 words \u{b7} 11 characters")
        );
        assert_eq!(
            detail("count hello world").as_deref(),
            Some("11 code points (10 without spaces) \u{b7} 11 UTF-16 units \u{b7} 11 UTF-8 bytes")
        );
        // One joined emoji: 7 code points, 11 UTF-16 units,
        // 25 UTF-8 bytes, and still one word.
        assert_eq!(
            text("count \u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}\u{200d}\u{1f466}").as_deref(),
            Some("1 word \u{b7} 7 characters")
        );
        assert_eq!(
            detail("words caf\u{e9}").as_deref(),
            Some("4 code points (4 without spaces) \u{b7} 4 UTF-16 units \u{b7} 5 UTF-8 bytes")
        );
        // A paste past the query cap still counts.
        let long = format!("count {}", "word ".repeat(100));
        assert_eq!(
            text(&long).as_deref(),
            Some("100 words \u{b7} 499 characters")
        );
        for bad in ["count", "count   ", "words", "hello world"] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn case_names_read_in_all_five_styles() {
        assert_eq!(
            text("case max retry count").as_deref(),
            Some("maxRetryCount")
        );
        assert_eq!(
            detail("case max retry count").as_deref(),
            Some("PascalCase MaxRetryCount \u{b7} snake_case max_retry_count \u{b7} kebab-case max-retry-count \u{b7} SCREAMING_SNAKE_CASE MAX_RETRY_COUNT")
        );
        assert_eq!(
            text("case snake maxRetryCount").as_deref(),
            Some("max_retry_count")
        );
        assert_eq!(
            text("case kebab XMLHttpRequest").as_deref(),
            Some("xml-http-request")
        );
        assert_eq!(
            text("case pascal user-first_name").as_deref(),
            Some("UserFirstName")
        );
        assert_eq!(
            text("case constant maxRetryCount").as_deref(),
            Some("MAX_RETRY_COUNT")
        );
        // Acronyms normalize rather than survive the round trip.
        assert_eq!(text("case userID").as_deref(), Some("userId"));
        assert_eq!(text("case version2Beta").as_deref(), Some("version2Beta"));
        for bad in [
            "case",
            "case   ",
            "case 123",
            "case hello!",
            "case a/b",
            "maxRetryCount",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn dates_read_weekday_span_and_offset() {
        assert_eq!(text("date 2026-12-24").as_deref(), Some("Thursday"));
        assert_eq!(
            detail("date 2026-12-24").as_deref(),
            Some("date 2026-12-24 \u{b7} day 358 of 365 \u{b7} Gregorian calendar")
        );
        assert_eq!(text("weekday 2000-02-29").as_deref(), Some("Tuesday"));
        assert_eq!(text("date 2024-02-29").as_deref(), Some("Thursday"));
        assert_eq!(
            text("date 2026-12-24 2027-01-01").as_deref(),
            Some("8 days")
        );
        assert_eq!(
            text("date 2027-01-01 to 2026-12-24").as_deref(),
            Some("-8 days")
        );
        assert_eq!(text("date 2026-12-24 2026-12-25").as_deref(), Some("1 day"));
        assert_eq!(text("date 2026-12-24 +30d").as_deref(), Some("2027-01-23"));
        assert_eq!(text("date 2024-03-01 -1d").as_deref(), Some("2024-02-29"));
        for bad in [
            "date",
            "date 2026-02-29",
            "date 1900-02-29",
            "date 2026-13-01",
            "date 2026-2-9",
            "date 0000-01-01",
            "date 2026-12-24 extra",
            "date 2026-12-24 +30x",
            "weekday 2026-12-24 2027-01-01",
            "2026-12-24",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn ip_addresses_read_by_their_special_use_block() {
        assert_eq!(
            text("ip 192.168.1.1").as_deref(),
            Some("Private \u{2014} 192.168.0.0/16")
        );
        assert_eq!(
            text("ip 10.0.0.5").as_deref(),
            Some("Private \u{2014} 10.0.0.0/8")
        );
        // The /12 boundary: 172.31 is private, 172.32 is not.
        assert_eq!(
            text("ip 172.31.255.255").as_deref(),
            Some("Private \u{2014} 172.16.0.0/12")
        );
        assert_eq!(
            text("ip 172.32.0.1").as_deref(),
            Some("Public range \u{2014} no special-use block")
        );
        assert_eq!(
            text("ip 127.0.0.1").as_deref(),
            Some("Loopback \u{2014} 127.0.0.0/8")
        );
        assert_eq!(
            text("ip 100.127.0.1").as_deref(),
            Some("Shared address space \u{2014} 100.64.0.0/10")
        );
        assert_eq!(
            text("ip 100.128.0.1").as_deref(),
            Some("Public range \u{2014} no special-use block")
        );
        assert_eq!(
            text("ip 169.254.1.1").as_deref(),
            Some("Link-local \u{2014} 169.254.0.0/16")
        );
        assert_eq!(
            text("ip 203.0.113.9").as_deref(),
            Some("Documentation \u{2014} TEST-NET")
        );
        assert_eq!(
            text("ip 224.0.0.251").as_deref(),
            Some("Multicast \u{2014} 224.0.0.0/4")
        );
        assert_eq!(
            text("ip 255.255.255.255").as_deref(),
            Some("Limited broadcast \u{2014} 255.255.255.255/32")
        );
        assert_eq!(
            text("ip 8.8.8.8").as_deref(),
            Some("Public range \u{2014} no special-use block")
        );
        assert_eq!(text("ip ::1").as_deref(), Some("Loopback \u{2014} ::1/128"));
        assert_eq!(
            text("ip [fe80::1]").as_deref(),
            Some("Link-local \u{2014} fe80::/10")
        );
        assert_eq!(
            text("ip fd00::1").as_deref(),
            Some("Unique-local \u{2014} fc00::/7")
        );
        assert_eq!(
            text("ip 2001:db8::1").as_deref(),
            Some("Documentation \u{2014} 2001:db8::/32 and 3fff::/20")
        );
        assert_eq!(
            text("ip ff02::1").as_deref(),
            Some("Multicast \u{2014} ff00::/8")
        );
        for bad in [
            "ip",
            "ip 999.1.1.1",
            "ip 192.168.1",
            "ip 01.2.3.4",
            "ip example.com",
            "ip fe80::1%eth0",
            "ip 192.168.1.1 extra",
            "192.168.1.1",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn mime_types_read_both_ways() {
        assert_eq!(text("mime .png").as_deref(), Some("image/png"));
        assert_eq!(text("mime png").as_deref(), Some("image/png"));
        assert_eq!(text("mime report.PDF").as_deref(), Some("application/pdf"));
        assert_eq!(text("mime js").as_deref(), Some("text/javascript"));
        assert_eq!(text("mime image/png").as_deref(), Some(".png"));
        assert_eq!(text("mime text/html").as_deref(), Some(".html, .htm"));
        assert_eq!(
            text("mime text/html;charset=utf-8").as_deref(),
            Some(".html, .htm")
        );
        assert_eq!(text("mime IMAGE/JPEG").as_deref(), Some(".jpg, .jpeg"));
        for bad in [
            "mime",
            "mime .xyz",
            "mime image/xyz",
            "mime .png extra",
            "mime .",
            ".png",
            "image/png",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn json_formats_and_minifies_without_touching_values() {
        let a = local_answer(r#"json format {"b":1,"a":[true,null,"x y"]}"#).expect("json answers");
        assert_eq!(
            a.text,
            "{\n  \"b\": 1,\n  \"a\": [\n    true,\n    null,\n    \"x y\"\n  ]\n}"
        );
        assert_eq!(a.detail, "json format \u{b7} valid \u{b7} 2 keys");
        // Minify is the inverse, and order, duplicate names,
        // string spellings and big integers survive exactly.
        assert_eq!(
            text("json minify { \"a\" : 123456789012345678901234567890 , \"a\" : \"\\u00e9\" }")
                .as_deref(),
            Some(r#"{"a":123456789012345678901234567890,"a":"\u00e9"}"#)
        );
        assert_eq!(
            text("JSON PRETTY [ 1 , 2 ]").as_deref(),
            Some("[\n  1,\n  2\n]")
        );
        assert_eq!(text("json format {}").as_deref(), Some("{}"));
        assert_eq!(text("json minify [ ]").as_deref(), Some("[]"));
        // A payload past the 200-char calculation cap still
        // answers, under its own cap.
        let long = format!("json minify [{}]", "1,".repeat(150) + "1");
        assert!(local_answer(&long).is_some());
        for bad in [
            "json format {\"a\":1,}",
            "json format {'a':1}",
            "json format {a:1}",
            "json format [01]",
            "json format [1.]",
            "json format [1e]",
            "json format [\"\\ud800\"]",
            "json format [\"\\udc00\"]",
            "json format [\"\\x\"]",
            "json format {\"a\":1} extra",
            "json format true",
            "json format",
            "json check {}",
            "{\"a\":1}",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn chmod_modes_read_both_ways() {
        let a = local_answer("chmod 755").expect("chmod answers");
        assert_eq!(a.text, "rwxr-xr-x");
        assert_eq!(
            a.detail,
            "chmod 755 \u{b7} owner read/write/execute \u{b7} group read/execute \u{b7} others read/execute"
        );
        assert_eq!(text("chmod 644").as_deref(), Some("rw-r--r--"));
        assert_eq!(text("chmod 600").as_deref(), Some("rw-------"));
        assert_eq!(text("chmod 000").as_deref(), Some("---------"));
        assert!(local_answer("chmod 000")
            .expect("answers")
            .detail
            .contains("owner no access"));
        // Special bits, both spellings.
        let suid = local_answer("chmod 4755").expect("setuid answers");
        assert_eq!(suid.text, "rwsr-xr-x");
        assert!(suid.detail.ends_with("setuid"), "{}", suid.detail);
        assert_eq!(text("chmod 1777").as_deref(), Some("rwxrwxrwt"));
        assert_eq!(text("chmod 2644").as_deref(), Some("rw-r-Sr--"));
        // Symbolic back to octal, incl. ls -l type letter.
        assert_eq!(text("chmod rwxr-xr-x").as_deref(), Some("755"));
        assert_eq!(text("chmod -rwxr-xr-x").as_deref(), Some("755"));
        assert_eq!(text("chmod drwxrwxrwt").as_deref(), Some("1777"));
        assert_eq!(text("CHMOD rw-------").as_deref(), Some("600"));
        // Absolute symbolic clauses read as the whole mode.
        assert_eq!(text("chmod u=rwx,go=rx").as_deref(), Some("755"));
        assert_eq!(text("chmod a=r").as_deref(), Some("444"));
        assert_eq!(text("chmod u=rw,go=").as_deref(), Some("600"));
        assert_eq!(text("chmod u=rwxs,g=rx,o=rx").as_deref(), Some("4755"));
        assert_eq!(text("chmod a=rwxt").as_deref(), Some("1777"));
        for bad in [
            "chmod 75",
            "chmod 888",
            "chmod 47555",
            "chmod u+x",
            "chmod u=rwx",
            "chmod u=rwx,u=r,go=rx",
            "chmod g=u,uo=r",
            "chmod a=rwX",
            "chmod o=s,ug=rx",
            "chmod =rwx",
            "chmod rwxr-xr",
            "chmod rwxr-xr-x extra",
            "chmod xwr-xr-x",
            "chmod rwxr-xr-s",
            "755",
        ] {
            assert_eq!(text(bad), None, "{bad} stays a search");
        }
    }

    #[test]
    fn cron_schedules_read_in_plain_words() {
        assert_eq!(
            text("cron 0 9 * * 1-5").as_deref(),
            Some("At 09:00, on Monday\u{2013}Friday")
        );
        assert_eq!(
            text("cron */15 * * * *").as_deref(),
            Some("Every 15 minutes")
        );
        assert_eq!(
            text("cron 30 4 1,15 * 5").as_deref(),
            Some("At 04:30, on day 1, 15 of the month or on Friday (either one matches)")
        );
        assert_eq!(
            text("cron 0 0 1 jan *").as_deref(),
            Some("At 00:00, on day 1 of the month, in January")
        );
        assert_eq!(
            text("cron 5 4 * * sun").as_deref(),
            Some("At 04:05, on Sunday")
        );
        assert_eq!(text("cron @weekly").as_deref(), Some("At 00:00, on Sunday"));
        // A star-step day field carries the star flag:
        // it ANDs with the weekday instead of OR-ing.
        assert_eq!(
            text("cron 0 0 */2 * 5").as_deref(),
            Some("At 00:00, on day every 2 of the month and on Friday (both must match)")
        );
        assert_eq!(
            text("cron 0 0 1 * */2").as_deref(),
            Some("At 00:00, on day 1 of the month and on every 2 (both must match)")
        );
        for query in [
            "cron",              // no schedule
            "cron 0 9 * *",      // four fields
            "cron 0 9 * * * *",  // six fields
            "cron 60 9 * * *",   // minute out of range
            "cron 0 24 * * *",   // hour out of range
            "cron 0 9 0 * *",    // day of month starts at 1
            "cron 0 9 * 13 *",   // month out of range
            "cron 0 9 * * 8",    // weekday out of range
            "cron 0 9 * * 5-1",  // reversed range
            "cron */0 * * * *",  // zero step
            "cron 2/5 * * * *",  // step needs a range or *
            "cron 0 9 * foo *",  // unknown name
            "crontab 0 9 * * *", // keyword must stand alone
            "0 9 * * 1-5",       // keyword required
        ] {
            assert_eq!(text(query), None, "query: {query:?}");
        }
    }

    #[test]
    fn uuid_reads_version_and_embedded_time() {
        // Standard test vectors: versions 1, 6 and 7 all
        // carry the same moment, 2022-02-22 19:22:22 UTC.
        for (query, want) in [
            (
                "uuid c232ab00-9414-11ec-b3c8-9f6bdeced846",
                "version 1 \u{b7} time-based \u{b7} 2022-02-22 19:22:22.000 UTC",
            ),
            (
                "uuid 1ec9414c-232a-6b00-b3c8-9f6bdeced846",
                "version 6 \u{b7} time-based, sortable \u{b7} 2022-02-22 19:22:22.000 UTC",
            ),
            (
                "uuid 017f22e2-79b0-7cc3-98c4-dc0c0c07398f",
                "version 7 \u{b7} time-based, sortable \u{b7} 2022-02-22 19:22:22.000 UTC",
            ),
            // Braced, URN-prefixed, bare and upper-case
            // spellings read the same; the row never echoes
            // the value back.
            (
                "UUID {017F22E2-79B0-7CC3-98C4-DC0C0C07398F}",
                "version 7 \u{b7} time-based, sortable \u{b7} 2022-02-22 19:22:22.000 UTC",
            ),
            (
                "uuid urn:uuid:550e8400-e29b-41d4-a716-446655440000",
                "version 4 \u{b7} random",
            ),
            (
                "uuid 6ba7b8109dad11d180b400c04fd430c8",
                "version 1 \u{b7} time-based \u{b7} 1998-02-04 22:13:53.151 UTC",
            ),
            (
                "uuid 00000000-0000-0000-0000-000000000000",
                "nil UUID \u{b7} all zero bits",
            ),
            (
                "uuid ffffffff-ffff-ffff-ffff-ffffffffffff",
                "max UUID \u{b7} all one bits",
            ),
            (
                "uuid 550e8400-e29b-41d4-c716-446655440000",
                "UUID \u{b7} reserved variant (110 bits), not the standard layout",
            ),
        ] {
            assert_eq!(text(query).as_deref(), Some(want), "query: {query:?}");
        }
        assert_eq!(
            detail("uuid 550e8400-e29b-41d4-a716-446655440000").as_deref(),
            Some("uuid \u{b7} read locally")
        );
        for query in [
            "uuid",                                        // no value
            "uuid 550e8400-e29b-41d4-a716",                // truncated
            "uuid 550e8400e29b41d4a71644665544000",        // 31 digits
            "uuid 550e8400-e29b-41d4-a716-44665544000g",   // non-hex
            "uuid 550e8400_e29b_41d4_a716_446655440000",   // wrong separators
            "uuid 550e8400-e29b-41d4-a716-446655440000 x", // trailing token
            "uuids 550e8400-e29b-41d4-a716-446655440000",  // keyword stands alone
            "550e8400-e29b-41d4-a716-446655440000",        // bare value stays a search
        ] {
            assert_eq!(text(query), None, "query: {query:?}");
        }
    }

    #[test]
    fn jwt_decode_reads_claims_without_echoing_the_token() {
        // {"alg":"HS256","typ":"JWT"} .
        // {"sub":"1234567890","name":"Ada","exp":1700000000} . sig
        let token = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.\
                     eyJzdWIiOiIxMjM0NTY3ODkwIiwibmFtZSI6IkFkYSIsImV4cCI6MTcwMDAwMDAwMH0.c2ln";
        let query = format!("jwt decode {token}");
        assert_eq!(
            text(&query).as_deref(),
            Some(r#"{"exp":1700000000,"name":"Ada","sub":"1234567890"}"#)
        );
        // Decoding is not verifying, the expiry reads as a
        // date, and the credential itself never echoes back.
        let row = detail(&query).expect("jwt detail");
        assert_eq!(
            row,
            "jwt decode · alg HS256 · signature not verified \
             · expires 2023-11-14 22:13:20 UTC"
        );
        assert!(!row.contains(token));
        // An unsigned token answers, but says so louder.
        // {"alg":"none"} . {"role":"admin"} . (empty)
        let unsigned = "jwt decode eyJhbGciOiJub25lIn0.eyJyb2xlIjoiYWRtaW4ifQ.";
        assert_eq!(text(unsigned).as_deref(), Some(r#"{"role":"admin"}"#));
        assert_eq!(
            detail(unsigned).as_deref(),
            Some("jwt decode · alg none · UNSIGNED, signature not verified")
        );
        // A real token outgrows the calculation cap; the
        // JWT path carries its own.
        let long_payload = format!(r#"{{"name":"{}"}}"#, "a".repeat(300));
        let seg = super::super::icons::base64_encode(long_payload.as_bytes())
            .trim_end_matches('=')
            .replace('+', "-")
            .replace('/', "_");
        let long_query = format!("jwt decode eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.{seg}.c2ln");
        assert!(long_query.chars().count() > MAX_QUERY_CHARS);
        assert_eq!(text(&long_query).as_deref(), Some(long_payload.as_str()));
        for query in [
            "jwt",                                                                     // no verb or token
            "jwt hello",          // no verb: stays a search
            "jwt decode",         // no token
            "jwt encode a.b.c",   // reading only, never minting
            "jwt decode a.b",     // two segments
            "jwt decode a.b.c.d", // four segments (encrypted shape)
            "jwt decode eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.bm90IGpzb24.c2ln", // payload not JSON
            "jwt decode eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.WzEsMl0.c2ln", // payload not an object
            "jwt decode eyJ0eXAiOiJKV1QifQ.eyJyb2xlIjoiYWRtaW4ifQ.c2ln", // header names no alg
            "jwt decode eyJhbGciOiJub25lIn0.eyJyb2xlIjoiYWRtaW4ifQ.c2ln", // none with a signature
            "jwt decode eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJyb2xlIjoiYWRtaW4ifQ.", // signed alg, no signature
            "jwt decode eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9=.eyJyb2xlIjoiYWRtaW4ifQ.c2ln", // padding is not a token shape
        ] {
            assert_eq!(text(query), None, "query: {query:?}");
        }
        // The bare token without the keyword stays a search.
        assert_eq!(text(token), None);
    }

    #[test]
    fn color_conversions() {
        assert_eq!(text("#ff8800 in rgb").as_deref(), Some("rgb(255, 136, 0)"));
        assert_eq!(text("#f80 in rgb").as_deref(), Some("rgb(255, 136, 0)"));
        assert_eq!(
            text("#FF8800 to hsl").as_deref(),
            Some("hsl(32, 100%, 50%)")
        );
        assert_eq!(text("rgb(255, 136, 0) in hex").as_deref(), Some("#ff8800"));
        assert_eq!(text("rgb(255 136 0) in hex").as_deref(), Some("#ff8800"));
        assert_eq!(text("rgb(100% 0% 0%) in hex").as_deref(), Some("#ff0000"));
        assert_eq!(
            text("hsl(210, 50%, 40%) in hex").as_deref(),
            Some("#336699")
        );
        assert_eq!(
            text("#336699 in hsl").as_deref(),
            Some("hsl(210, 50%, 40%)")
        );
        assert_eq!(text("hsl(-150 50% 40%) in hex").as_deref(), Some("#336699"));
        assert_eq!(text("#808080 in hsl").as_deref(), Some("hsl(0, 0%, 50.2%)"));
        // Alpha rides through every target.
        assert_eq!(
            text("#ff880080 in rgb").as_deref(),
            Some("rgba(255, 136, 0, 0.5)")
        );
        assert_eq!(
            text("rgba(255, 136, 0, 0.5) in hex").as_deref(),
            Some("#ff880080")
        );
        assert_eq!(
            text("rgb(255 136 0 / 50%) in hsl").as_deref(),
            Some("hsla(32, 100%, 50%, 0.5)")
        );
        assert_eq!(text("#f808 in hex").as_deref(), Some("#ff880088"));
        for query in [
            "#ff8800",               // bare color: stays a search
            "#ff880 in rgb",         // five digits is no CSS shape
            "#gg0000 in rgb",        // not hex digits
            "rgb(256, 0, 0) in hex", // out of range, never clamped
            "rgb(-1, 0, 0) in hex",
            "rgb(1, 2) in hex",        // missing channel
            "rgb(1, 2, 3, 2) in hex",  // alpha out of range
            "hsl(210, 50, 40) in hex", // saturation/lightness need %
            "hsl(210, 150%, 40%) in hex",
            "red in hex",      // named colors stay searches
            "#ff8800 in cmyk", // not a target Pico answers
            "#ff8800 rgb",     // no separator
        ] {
            assert_eq!(text(query), None, "query: {query:?}");
        }
        assert_eq!(
            text("#ff88 in rgb").as_deref(),
            Some("rgba(255, 255, 136, 0.53)")
        );
        // Alpha 0.999 is not opaque, however it rounds.
        assert_eq!(
            text("rgba(255, 136, 0, 0.999) in rgb").as_deref(),
            Some("rgba(255, 136, 0, 0.999)")
        );
        assert_eq!(
            text("rgba(255, 136, 0, 0.999) in hex").as_deref(),
            Some("#ff8800ff")
        );
        assert_eq!(
            text("rgba(255, 136, 0, 1) in rgb").as_deref(),
            Some("rgb(255, 136, 0)")
        );
        // Near-endpoint alphas widen past six places
        // instead of rounding onto the endpoint they do
        // not sit on.
        assert_eq!(
            text("rgba(255, 136, 0, 0.9999999) in rgb").as_deref(),
            Some("rgba(255, 136, 0, 0.9999999)")
        );
        assert_eq!(
            text("rgba(255, 136, 0, 0.0000001) in rgb").as_deref(),
            Some("rgba(255, 136, 0, 0.0000001)")
        );
    }

    #[test]
    fn unix_timestamps() {
        assert_eq!(
            text("unix 1700000000").as_deref(),
            Some("2023-11-14 22:13:20 UTC")
        );
        assert_eq!(
            text("timestamp 0").as_deref(),
            Some("1970-01-01 00:00:00 UTC")
        );
        assert_eq!(text("unix -1").as_deref(), Some("1969-12-31 23:59:59 UTC"));
        // Leap day, and the century rule on both sides.
        assert_eq!(
            text("unix 951782400").as_deref(),
            Some("2000-02-29 00:00:00 UTC")
        );
        assert_eq!(
            text("unix -2203891200").as_deref(),
            Some("1900-03-01 00:00:00 UTC")
        );
        assert_eq!(
            text("unix ms 1700000000123").as_deref(),
            Some("2023-11-14 22:13:20.123 UTC")
        );
        assert_eq!(
            text("unix ms -1").as_deref(),
            Some("1969-12-31 23:59:59.999 UTC")
        );
        assert_eq!(
            text("UNIX 1_700_000_000").as_deref(),
            Some("2023-11-14 22:13:20 UTC")
        );
        assert_eq!(
            detail("timestamp ms 1700000000123").as_deref(),
            Some("unix ms 1700000000123")
        );
        // Reverse: a UTC date reads back as a timestamp.
        assert_eq!(
            text("unix 2023-11-14 22:13:20").as_deref(),
            Some("1700000000")
        );
        assert_eq!(text("unix 1970-01-01").as_deref(), Some("0"));
        assert_eq!(
            text("unix ms 2023-11-14 22:13:20").as_deref(),
            Some("1700000000000")
        );
        assert_eq!(text("unix 2000-02-29").as_deref(), Some("951782400"));
        assert_eq!(text("unix 1969-12-31 23:59:59").as_deref(), Some("-1"));
        for query in [
            "1700000000",               // bare number: stays a search
            "unix",                     // no value
            "unix now",                 // words stay searches
            "unix 2023-02-30",          // impossible date, never rolled over
            "unix 1900-02-29",          // century rule
            "unix 2023-11-14 24:00:00", // hour out of range
            "unix 2023-11-14 22:-1:00", // negative minute
            "unix 2023-11-14 -1:13:20", // negative hour
            "unix 2023-11-14 22:13:-1", // negative second
            "unix 2023-+1-14",          // signed month
            "unix 2023-11-14 22:13",    // partial time
            "unix 1700000000.5",        // whole values only
            "unix 1e9",                 // no exponent spellings
            "unix 253402300800",        // past year 9999
            "unix -62167219201",        // before year 0000
            "unix ms",                  // unit with no value
            "unix 1700000000 please",
        ] {
            assert_eq!(text(query), None, "query: {query:?}");
        }
    }

    #[test]
    fn detail_rows() {
        assert_eq!(detail("2  +  2").as_deref(), Some("2 + 2"));
        assert_eq!(detail("5 feet in meters").as_deref(), Some("5 ft in m"));
        assert_eq!(detail("15% of 200").as_deref(), Some("15% of 200"));
    }

    #[test]
    fn non_calculations_answer_none() {
        for query in [
            "",
            "   ",
            "hello",
            "hello world",
            "note: buy milk",
            "buy 2 apples",
            "what is 2+2",
            "2+2 please",
            "example.com",
            "www.example.com",
            "https://example.com/path",
            "localhost:3000",
            "192.168.1.1",
            "1.2.3",
            "42",
            "-42",
            "+42",
            "(42)",
            "pi",
            "e",
            "12:30",
            "2026-12-21",
            "12/25/2026",
            "25-12-2026",
            "555-123-4567",
            "+1-555-123-4567",
            "0793 859 701",
            "2 3",
            "5 ft",
            "ft in m",
            "5 ft in",
            "5 ft in kg",
            "5 blarg in m",
            "5 metersx in cm",
            "in m",
        ] {
            assert_eq!(text(query), None, "query: {query:?}");
        }
    }

    #[test]
    fn malformed_and_undefined_answer_none() {
        for query in [
            "2+",
            "(2+3",
            "2+3)",
            "2+*3",
            "sqrt()",
            "sqrt(4",
            "sqrt 4",
            "foo(2)",
            "min()",
            "round(1,2,3)",
            "1/0",
            "0/0",
            "5 % 0",
            "10^400",
            "sqrt(-1)",
            "ln(0)",
            "log10(-5)",
            "asin(2)",
            "2^^3",
            "((2)",
            "15% of",
            "15% of abc",
            "% of 200",
        ] {
            assert_eq!(text(query), None, "query: {query:?}");
        }
        // Over the length cap, and past the nesting cap.
        assert_eq!(text(&"1+".repeat(150)), None);
        let deep = format!("{}1+1{}", "(".repeat(100), ")".repeat(100));
        assert_eq!(text(&deep), None);
    }
}
