//! Instant answer cards computed locally and deterministically, no
//! external API call needed — the two kinds of query where a fixed
//! computation genuinely is the whole answer: arithmetic and unit
//! conversion.
//!
//! **Scoped down from the feature request in one specific way, stated
//! plainly:** currency conversion ("Convert 100 USD to EUR") needs a
//! live, continuously-updated exchange rate feed — there's no way to
//! answer that correctly with a static table, and shipping a
//! hardcoded/stale rate table would silently give wrong answers that
//! *look* authoritative, which is worse than not answering. This module
//! implements physical unit conversion (length, mass, volume,
//! temperature — all fixed, unchanging conversion factors) and
//! arithmetic, not currency. A currency card would need
//! `crate::ai::client` or a dedicated FX-rate API call wired in
//! separately, with the response clearly timestamped as "as of [time],"
//! which is a different (and honestly, fairly small) follow-up task.
//!
//! Knowledge-panel-style factual cards ("what's the capital of France")
//! are **not** implemented here at all — that needs either a curated
//! local knowledge base (a real, separate content-curation effort, not
//! a code change) or a call out to `crate::ai::summarize` over indexed
//! content, which already exists as a separate, general-purpose
//! capability rather than needing a bespoke "instant answer" path.

use std::fmt;

#[derive(Debug, Clone, PartialEq)]
pub enum InstantAnswer {
    Calculation { expression: String, result: f64 },
    UnitConversion { from: String, to: String, input: f64, result: f64 },
    /// An answer that is already a finished line of text.
    Text { kind: &'static str, text: String },
}

impl InstantAnswer {
    /// The machine-readable name of this kind of answer.
    pub fn kind(&self) -> &'static str {
        match self {
            InstantAnswer::Calculation { .. } => "calculation",
            InstantAnswer::UnitConversion { .. } => "unit_conversion",
            InstantAnswer::Text { kind, .. } => kind,
        }
    }
}

impl fmt::Display for InstantAnswer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            InstantAnswer::Calculation { expression, result } => {
                write!(f, "{expression} = {result}")
            }
            InstantAnswer::UnitConversion { from, to, input, result } => {
                write!(f, "{input} {from} = {result} {to}")
            }
            InstantAnswer::Text { text, .. } => f.write_str(text),
        }
    }
}

/// Tries to answer `query` as an instant-answer card. Returns `None` if
/// the query doesn't look like arithmetic or a unit conversion — callers
/// should fall through to normal search in that case, this is meant as
/// a fast-path check tried before/alongside a real search, not a
/// replacement for one.
pub fn try_answer(query: &str) -> Option<InstantAnswer> {
    if let Some(conversion) = try_unit_conversion(query) {
        return Some(conversion);
    }
    let lower = query.trim().trim_end_matches('?').to_lowercase();
    let lower = lower.strip_prefix("what is ").unwrap_or(&lower);
    try_calculation(lower)
        .or_else(|| try_number_base(lower))
        .or_else(|| try_color(lower))
        .or_else(|| try_days_until(lower, chrono::Utc::now().date_naive()))
}

/// Whether `answer`, found for `query`, is all there is to say, so that pages
/// which happen to have the same numbers on them are only noise. "9/11" and
/// "2026-12-27" look like sums, but usually are not meant as one.
pub fn is_complete(answer: &InstantAnswer, query: &str) -> bool {
    match answer {
        InstantAnswer::Calculation { .. } => {
            let is_written_like_a_date = !query.contains(' ')
                && query.split(['-', '/']).all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()));
            !is_written_like_a_date
        }
        _ => true,
    }
}

/// `"255 to hex"`, `"0xff in decimal"`, `"0b101 to octal"`.
fn try_number_base(query: &str) -> Option<InstantAnswer> {
    let query = query.strip_prefix("convert ").unwrap_or(query);
    let (number, base) = query.split_once(" to ").or_else(|| query.split_once(" in "))?;
    let number = number.trim();
    let value = match number.get(..2) {
        Some("0x") => u64::from_str_radix(&number[2..], 16),
        Some("0b") => u64::from_str_radix(&number[2..], 2),
        Some("0o") => u64::from_str_radix(&number[2..], 8),
        _ => number.parse(),
    }
    .ok()?;
    let converted = match base.trim() {
        "hex" | "hexadecimal" => format!("0x{value:x}"),
        "binary" => format!("0b{value:b}"),
        "octal" => format!("0o{value:o}"),
        "decimal" => value.to_string(),
        _ => return None,
    };
    Some(InstantAnswer::Text { kind: "number_base", text: format!("{number} = {converted}") })
}

/// `"#ff8800"`, shown as RGB and HSL.
fn try_color(query: &str) -> Option<InstantAnswer> {
    let digits = query.strip_prefix('#')?;
    if digits.len() != 6 || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let value = u32::from_str_radix(digits, 16).ok()?;
    let (r, g, b) = (value >> 16, value >> 8 & 0xff, value & 0xff);
    let [rf, gf, bf] = [r, g, b].map(|channel| f64::from(channel) / 255.0);
    let (max, min) = (rf.max(gf).max(bf), rf.min(gf).min(bf));
    let (range, lightness) = (max - min, (max + min) / 2.0);
    let hue = if range == 0.0 {
        0.0
    } else if max == rf {
        60.0 * ((gf - bf) / range).rem_euclid(6.0)
    } else if max == gf {
        60.0 * ((bf - rf) / range + 2.0)
    } else {
        60.0 * ((rf - gf) / range + 4.0)
    };
    let saturation = if range == 0.0 { 0.0 } else { range / (1.0 - (2.0 * lightness - 1.0).abs()) };
    Some(InstantAnswer::Text {
        kind: "color",
        text: format!(
            "#{digits} = rgb({r}, {g}, {b}) = hsl({hue:.0}, {:.0}%, {:.0}%)",
            saturation * 100.0,
            lightness * 100.0
        ),
    })
}

/// `"days until 2027-03-01"`, `"days until 1 march"`, `"days until christmas"`.
fn try_days_until(query: &str, today: chrono::NaiveDate) -> Option<InstantAnswer> {
    use chrono::{Datelike, NaiveDate};
    let query = query.strip_prefix("how many ").unwrap_or(query);
    let target = query.strip_prefix("days until ").or_else(|| query.strip_prefix("days till "))?.trim();
    let date = NaiveDate::parse_from_str(target, "%Y-%m-%d").ok().or_else(|| {
        let day_and_month = match target {
            "christmas" => "25 december",
            "new year" | "new years" | "new year's day" => "1 january",
            "halloween" => "31 october",
            other => other,
        };
        // Without a year, the next time that day comes round.
        let on_year = |year: i32| {
            let text = format!("{day_and_month} {year}");
            NaiveDate::parse_from_str(&text, "%d %B %Y")
                .or_else(|_| NaiveDate::parse_from_str(&text, "%B %d %Y"))
                .ok()
        };
        (today.year()..=today.year() + 8).filter_map(on_year).find(|date| *date >= today)
    })?;
    let days = (date - today).num_days();
    let when = date.format("%A, %-d %B %Y");
    let text = match days {
        0 => format!("{when} is today"),
        1 => format!("1 day until {when}"),
        -1 => format!("{when} was yesterday"),
        2.. => format!("{days} days until {when}"),
        _ => format!("{when} was {} days ago", -days),
    };
    Some(InstantAnswer::Text { kind: "days_until", text })
}

/// Drops the noise binary fractions leave behind (0.1 + 0.2).
fn tidy(value: f64) -> f64 {
    format!("{value:.12e}").parse().unwrap_or(value)
}

fn try_calculation(query: &str) -> Option<InstantAnswer> {
    let trimmed = query.trim().trim_end_matches('=').trim_end();
    let plain = trimmed.replace('×', "*").replace('÷', "/").replace(" of ", " @ ");
    // Only attempt this for queries that are plausibly "just math" —
    // require at least one operator and only expression-shaped
    // characters, so an ordinary text query never gets misinterpreted.
    let looks_like_math = plain
        .chars()
        .all(|c| c.is_ascii_digit() || "+-*/^%@(). ".contains(c))
        && plain.trim_end_matches('%').chars().any(|c| "+-*/^%@".contains(c))
        && plain.chars().any(|c| c.is_ascii_digit());
    if !looks_like_math {
        return None;
    }
    let result = evaluate_expression(&plain)?;
    let because = match result {
        _ if result.is_nan() && plain.contains(['/', '%']) => "dividing by zero is undefined",
        _ if result.is_nan() => "it is not a real number",
        _ if result.is_infinite() => "the result is too large",
        _ => return Some(InstantAnswer::Calculation { expression: trimmed.to_string(), result: tidy(result) }),
    };
    Some(InstantAnswer::Text { kind: "calculation_error", text: format!("{trimmed} has no answer: {because}") })
}

/// A small recursive-descent parser/evaluator for `+ - * / ^ %`, "of" (written
/// `@`) and
/// parentheses over floating-point numbers — standard operator
/// precedence (`^` binds tightest and right-associates, then `* /`,
/// then `+ -`), no external expression-evaluation crate needed for
/// something this contained.
fn evaluate_expression(expr: &str) -> Option<f64> {
    let tokens = tokenize_expression(expr)?;
    let mut pos = 0;
    let result = parse_add_sub(&tokens, &mut pos)?;
    if pos != tokens.len() {
        return None; // trailing garbage the parser couldn't consume
    }
    Some(result)
}

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Num(f64),
    Plus,
    Minus,
    Star,
    Slash,
    Caret,
    Percent,
    Of,
    LParen,
    RParen,
}

fn tokenize_expression(expr: &str) -> Option<Vec<Tok>> {
    let mut tokens = Vec::new();
    let chars: Vec<char> = expr.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match c {
            ' ' => i += 1,
            '+' => {
                tokens.push(Tok::Plus);
                i += 1;
            }
            '-' => {
                tokens.push(Tok::Minus);
                i += 1;
            }
            '*' => {
                tokens.push(Tok::Star);
                i += 1;
            }
            '/' => {
                tokens.push(Tok::Slash);
                i += 1;
            }
            '%' => {
                tokens.push(Tok::Percent);
                i += 1;
            }
            '@' => {
                tokens.push(Tok::Of);
                i += 1;
            }
            '^' => {
                tokens.push(Tok::Caret);
                i += 1;
            }
            '(' => {
                tokens.push(Tok::LParen);
                i += 1;
            }
            ')' => {
                tokens.push(Tok::RParen);
                i += 1;
            }
            c if c.is_ascii_digit() || c == '.' => {
                let start = i;
                while i < chars.len() && (chars[i].is_ascii_digit() || chars[i] == '.') {
                    i += 1;
                }
                let text: String = chars[start..i].iter().collect();
                tokens.push(Tok::Num(text.parse().ok()?));
            }
            _ => return None,
        }
    }
    Some(tokens)
}

fn parse_add_sub(tokens: &[Tok], pos: &mut usize) -> Option<f64> {
    let mut value = parse_mul_div(tokens, pos)?;
    while let Some(sign @ (Tok::Plus | Tok::Minus)) = tokens.get(*pos) {
        *pos += 1;
        let start = *pos;
        let mut change = parse_mul_div(tokens, pos)?;
        // "200 + 10%" adds 10% of the 200.
        let is_percentage = tokens[*pos - 1] == Tok::Percent
            && !tokens[start..*pos].iter().any(|tok| matches!(tok, Tok::Star | Tok::Slash | Tok::Of));
        if is_percentage {
            change *= value;
        }
        value += if *sign == Tok::Plus { change } else { -change };
    }
    Some(value)
}

fn parse_mul_div(tokens: &[Tok], pos: &mut usize) -> Option<f64> {
    // Not infinity, which would make 1 / (1 / 0) come out as 0.
    let by = |divisor: f64| if divisor == 0.0 { f64::NAN } else { divisor };
    let mut value = parse_power(tokens, pos)?;
    while let Some(operator @ (Tok::Star | Tok::Of | Tok::Slash | Tok::Percent)) = tokens.get(*pos) {
        *pos += 1;
        let operand = parse_power(tokens, pos)?;
        match operator {
            Tok::Slash => value /= by(operand),
            Tok::Percent => value %= by(operand),
            _ => value *= operand,
        }
    }
    Some(value)
}

fn parse_power(tokens: &[Tok], pos: &mut usize) -> Option<f64> {
    let base = parse_unary(tokens, pos)?;
    if matches!(tokens.get(*pos), Some(Tok::Caret)) {
        *pos += 1;
        let exponent = parse_power(tokens, pos)?; // right-associative
        return Some(base.powf(exponent));
    }
    Some(base)
}

fn parse_unary(tokens: &[Tok], pos: &mut usize) -> Option<f64> {
    if matches!(tokens.get(*pos), Some(Tok::Minus)) {
        *pos += 1;
        return Some(-parse_unary(tokens, pos)?);
    }
    let value = parse_atom(tokens, pos)?;
    // "10 % 3" is what remains; otherwise the sign means hundredths.
    let is_remainder = matches!(tokens.get(*pos + 1), Some(Tok::Num(_) | Tok::LParen));
    if tokens.get(*pos) == Some(&Tok::Percent) && !is_remainder {
        *pos += 1;
        return Some(value / 100.0);
    }
    Some(value)
}

fn parse_atom(tokens: &[Tok], pos: &mut usize) -> Option<f64> {
    match tokens.get(*pos) {
        Some(Tok::Num(n)) => {
            *pos += 1;
            Some(*n)
        }
        Some(Tok::LParen) => {
            *pos += 1;
            let value = parse_add_sub(tokens, pos)?;
            if matches!(tokens.get(*pos), Some(Tok::RParen)) {
                *pos += 1;
                Some(value)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// A physical unit and the family (length/mass/volume/temperature) it
/// belongs to — conversions only make sense within the same family.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Family {
    Length,
    Mass,
    Volume,
    Temperature,
}

/// `(unit name as it appears in a query, family, factor to convert TO
/// the family's base unit)`. Temperature is handled specially (affine,
/// not just a scale factor) — see `convert_temperature`.
const UNITS: &[(&str, Family, f64)] = &[
    // Length, base unit: meters.
    ("mm", Family::Length, 0.001),
    ("cm", Family::Length, 0.01),
    ("m", Family::Length, 1.0),
    ("km", Family::Length, 1000.0),
    ("millimeter", Family::Length, 0.001),
    ("millimetre", Family::Length, 0.001),
    ("centimeter", Family::Length, 0.01),
    ("centimetre", Family::Length, 0.01),
    ("meter", Family::Length, 1.0),
    ("metre", Family::Length, 1.0),
    ("kilometer", Family::Length, 1000.0),
    ("kilometre", Family::Length, 1000.0),
    ("in", Family::Length, 0.0254),
    ("inch", Family::Length, 0.0254),
    ("inches", Family::Length, 0.0254),
    ("ft", Family::Length, 0.3048),
    ("feet", Family::Length, 0.3048),
    ("foot", Family::Length, 0.3048),
    ("yd", Family::Length, 0.9144),
    ("yard", Family::Length, 0.9144),
    ("mi", Family::Length, 1609.344),
    ("mile", Family::Length, 1609.344),
    ("miles", Family::Length, 1609.344),
    // Mass, base unit: grams.
    ("mg", Family::Mass, 0.001),
    ("g", Family::Mass, 1.0),
    ("kg", Family::Mass, 1000.0),
    ("gram", Family::Mass, 1.0),
    ("kilogram", Family::Mass, 1000.0),
    ("tonne", Family::Mass, 1000000.0),
    ("oz", Family::Mass, 28.349523125),
    ("ounce", Family::Mass, 28.349523125),
    ("lb", Family::Mass, 453.59237),
    ("lbs", Family::Mass, 453.59237),
    ("pound", Family::Mass, 453.59237),
    ("pounds", Family::Mass, 453.59237),
    // Volume, base unit: liters.
    ("ml", Family::Volume, 0.001),
    ("l", Family::Volume, 1.0),
    ("liter", Family::Volume, 1.0),
    ("liters", Family::Volume, 1.0),
    ("litre", Family::Volume, 1.0),
    ("milliliter", Family::Volume, 0.001),
    ("millilitre", Family::Volume, 0.001),
    ("gal", Family::Volume, 3.785411784),
    ("gallon", Family::Volume, 3.785411784),
    ("gallons", Family::Volume, 3.785411784),
    ("cup", Family::Volume, 0.2365882365),
    ("cups", Family::Volume, 0.2365882365),
    // Temperature: handled via `convert_temperature`, factor unused.
    ("c", Family::Temperature, 0.0),
    ("celsius", Family::Temperature, 0.0),
    ("f", Family::Temperature, 0.0),
    ("fahrenheit", Family::Temperature, 0.0),
    ("k", Family::Temperature, 0.0),
    ("kelvin", Family::Temperature, 0.0),
];

fn find_unit(name: &str) -> Option<&(&'static str, Family, f64)> {
    let lower = name.to_lowercase();
    let find = |name: &str| UNITS.iter().find(|(n, _, _)| *n == name);
    find(&lower).or_else(|| find(lower.strip_suffix('s').filter(|one| one.len() > 3)?))
}

fn try_unit_conversion(query: &str) -> Option<InstantAnswer> {
    let lower = query.trim().trim_end_matches('?').to_lowercase();
    let lower = ["convert ", "what is "].iter().find_map(|start| lower.strip_prefix(start)).unwrap_or(&lower);
    // "5km" is "5 km".
    let unit_at = lower.find(|c: char| c.is_ascii_alphabetic()).filter(|at| lower[..*at].ends_with(|c: char| c.is_ascii_digit()));
    let spaced = unit_at.map(|at| format!("{} {}", &lower[..at], &lower[at..]));
    let parts: Vec<&str> = spaced.as_deref().unwrap_or(lower).split_whitespace().collect();
    // An "in" between two units is no inch: "10 in to cm", "5 miles in km".
    let (number, from, to) = match parts[..] {
        [number, from, "to" | "in" | "into" | "as", to] | [number, from, to] => (number, from, to),
        ["how", "many", to, "in", number, from] => (number, from, to),
        _ => return None,
    };
    let input: f64 = number.parse().ok()?;
    let (from_name, from_family, from_factor) = find_unit(from)?;
    let (to_name, to_family, to_factor) = find_unit(to)?;
    if from_family != to_family {
        return None;
    }

    let result = if *from_family == Family::Temperature {
        convert_temperature(input, from, to)?
    } else {
        let base_value = input * from_factor;
        base_value / to_factor
    };

    Some(InstantAnswer::UnitConversion {
        from: from_name.to_string(),
        to: to_name.to_string(),
        input,
        result: round_to(result, 4),
    })
}

fn convert_temperature(value: f64, from: &str, to: &str) -> Option<f64> {
    let celsius = match normalize_temp_unit(from)? {
        'c' => value,
        'f' => (value - 32.0) * 5.0 / 9.0,
        'k' => value - 273.15,
        _ => return None,
    };
    let result = match normalize_temp_unit(to)? {
        'c' => celsius,
        'f' => celsius * 9.0 / 5.0 + 32.0,
        'k' => celsius + 273.15,
        _ => return None,
    };
    Some(result)
}

fn normalize_temp_unit(name: &str) -> Option<char> {
    match name {
        "c" | "celsius" => Some('c'),
        "f" | "fahrenheit" => Some('f'),
        "k" | "kelvin" => Some('k'),
        _ => None,
    }
}

fn round_to(value: f64, decimals: u32) -> f64 {
    let factor = 10f64.powi(decimals as i32);
    (value * factor).round() / factor
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evaluates_basic_arithmetic_with_precedence() {
        assert_eq!(evaluate_expression("2 + 3 * 4"), Some(14.0));
        assert_eq!(evaluate_expression("(2 + 3) * 4"), Some(20.0));
        assert_eq!(evaluate_expression("2 ^ 3 ^ 2"), Some(512.0)); // right-associative: 2^(3^2)
        assert_eq!(evaluate_expression("-5 + 3"), Some(-2.0));
    }

    #[test]
    fn division_by_zero_is_no_number_rather_than_infinity() {
        assert!(evaluate_expression("1 / 0").unwrap().is_nan());
    }

    #[test]
    fn try_answer_recognizes_a_math_query() {
        let answer = try_answer("12 * (3 + 4)").unwrap();
        assert_eq!(
            answer,
            InstantAnswer::Calculation {
                expression: "12 * (3 + 4)".to_string(),
                result: 84.0
            }
        );
    }

    #[test]
    fn answers_percentages_number_bases_and_colours() {
        let text = |query| try_answer(query).map(|answer| answer.to_string());
        assert_eq!(text("0.1 + 0.2").unwrap(), "0.1 + 0.2 = 0.3");
        assert_eq!(text("What is 15% of 80?").unwrap(), "15% of 80 = 12");
        assert_eq!(text("255 to hex").unwrap(), "255 = 0xff");
        assert_eq!(text("0xFF in decimal").unwrap(), "0xff = 255");
        assert_eq!(text("#ff8800").unwrap(), "#ff8800 = rgb(255, 136, 0) = hsl(32, 100%, 50%)");
        assert_eq!(text("#808080").unwrap(), "#808080 = rgb(128, 128, 128) = hsl(0, 0%, 50%)");
        assert_eq!(text("(50+30)% of 200").unwrap(), "(50+30)% of 200 = 160");
        assert_eq!(text("(10% of 50) + 3").unwrap(), "(10% of 50) + 3 = 8");
        assert_eq!(text("200 + 10%").unwrap(), "200 + 10% = 220");
        assert_eq!(text("10 % 3").unwrap(), "10 % 3 = 1");
        assert_eq!(text("50% * 30").unwrap(), "50% * 30 = 15");
        for ordinary in ["100%", "5 to 9", "é in hex", "#rust", "days until", "10% of people", "guide to binary"] {
            assert_eq!(text(ordinary), None, "{ordinary}");
        }
    }

    #[test]
    fn counts_days_to_the_next_time_a_date_comes_round() {
        let today = chrono::NaiveDate::from_ymd_opt(2026, 12, 26).unwrap();
        let text = |query| try_days_until(query, today).map(|answer| answer.to_string());
        assert_eq!(text("days until 2026-12-31").unwrap(), "5 days until Thursday, 31 December 2026");
        assert_eq!(text("days until christmas").unwrap(), "364 days until Saturday, 25 December 2027");
        assert_eq!(text("days until march 1").unwrap(), "65 days until Monday, 1 March 2027");
        assert_eq!(text("days until 29 february").unwrap(), "430 days until Tuesday, 29 February 2028");
        assert_eq!(text("days until 2026-12-26").unwrap(), "Saturday, 26 December 2026 is today");
        assert_eq!(text("days until payday"), None);
    }

    #[test]
    fn try_answer_returns_none_for_ordinary_text_queries() {
        assert_eq!(try_answer("rust ownership guide"), None);
    }

    #[test]
    fn converts_length_units() {
        let answer = try_answer("10 km to miles").unwrap();
        match answer {
            InstantAnswer::UnitConversion { result, .. } => {
                assert!((result - 6.2137).abs() < 0.001);
            }
            _ => panic!("expected a unit conversion"),
        }
    }

    #[test]
    fn converts_temperature_with_affine_formula() {
        let answer = try_answer("100 celsius to fahrenheit").unwrap();
        match answer {
            InstantAnswer::UnitConversion { result, .. } => {
                assert!((result - 212.0).abs() < 0.001);
            }
            _ => panic!("expected a unit conversion"),
        }
    }

    #[test]
    fn understands_the_ways_to_ask_for_a_conversion() {
        for query in ["5 miles in km", "5 miles to km", "5miles in kilometers", "convert 5 mi km", "how many km in 5 miles?"] {
            match try_answer(query) {
                Some(InstantAnswer::UnitConversion { result, .. }) => assert_eq!(result, 8.0467, "{query}"),
                other => panic!("{query}: {other:?}"),
            }
        }
        assert!(try_answer("10 in to cm").unwrap().to_string().contains("25.4"));
        assert_eq!(try_answer("10 people in paris"), None);
    }

    #[test]
    fn says_why_a_sum_has_no_answer() {
        for query in ["10/0", "5 / (3 - 3)", "1/(1/0)", "5 % 0"] {
            assert!(try_answer(query).unwrap().to_string().contains("dividing by zero"), "{query}");
        }
        assert!(try_answer("9^9^9").unwrap().to_string().contains("too large"));
    }

    #[test]
    fn dates_that_look_like_sums_still_find_pages() {
        let complete = |query| is_complete(&try_answer(query).unwrap(), query);
        assert!(!complete("9/11") && !complete("2026-12-27"));
        assert!(complete("10/0") && complete("12 / 5") && complete("5 miles in km"));
    }

    #[test]
    fn mismatched_unit_families_are_not_converted() {
        assert_eq!(try_answer("10 km to kg"), None);
    }

    #[test]
    fn currency_conversion_is_explicitly_not_supported() {
        // "USD"/"EUR" aren't in the physical-unit table at all, so this
        // correctly falls through to None (search) rather than silently
        // producing a wrong/stale exchange rate — see the module doc
        // comment for why that's the intended behavior, not a bug.
        assert_eq!(try_answer("100 usd to eur"), None);
    }
}
