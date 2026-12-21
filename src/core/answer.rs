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
//! - `gal` is the US gallon. `t`/`tonne` is 1000 kg; `ton` is
//!   the 2000 lb short ton.
//! - A comma inside a number is a thousands separator only when
//!   it sits directly between a digit and exactly three digits
//!   (`1,000 + 2` is 1002); otherwise it separates function
//!   arguments (`min(1,2)` is 1, `min(1,000,2)` is 2).
//! - `%` is modulo when an operand follows it (`10 % 3` is 1)
//!   and a postfix divide-by-100 otherwise (`50%` is 0.5).
//!   `15% of 200` is 30.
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
    if trimmed.is_empty() || trimmed.chars().count() > MAX_QUERY_CHARS {
        return None;
    }
    // One leading or trailing `=` is decoration (`=2+2`, `2+2=`).
    let stripped = trimmed.strip_prefix('=').unwrap_or(trimmed).trim();
    let stripped = stripped.strip_suffix('=').unwrap_or(stripped).trim();
    if stripped.is_empty() || is_date_or_phone(stripped) {
        return None;
    }
    try_percent_of(stripped)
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
    Time,
    Speed,
    Volume,
}

struct Unit {
    /// Canonical symbol shown in the answer, e.g. `km`, `°C`.
    symbol: &'static str,
    category: Category,
    /// Multiplier into the category base unit (metre, kilogram,
    /// byte, second, metre/second, litre). Temperature is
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
    // Time, base second.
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
    fn time_speed_volume_conversions() {
        assert_eq!(text("2 h in min").as_deref(), Some("120 min"));
        assert_eq!(text("90 s in min").as_deref(), Some("1.5 min"));
        assert_eq!(text("1500 ms in s").as_deref(), Some("1.5 s"));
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
