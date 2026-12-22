//! BSON values as Extended JSON v2, written and read by the driver itself.
//!
//! Written: [`write`] renders a value in canonical or relaxed Extended JSON with the driver's own rules, so every
//! number is exact: 64-bit integers and `Decimal128` are written from their own digits and never pass through `f64`,
//! dates from their milliseconds, and binary data as base64 with its subtype. Grid cells use relaxed mode (readable
//! numbers and ISO dates between 1970 and 9999) and exports canonical mode (every type named).
//!
//! Read: [`parse_document`] reads a JSON text the user typed into a BSON document, keeping the order of its keys (a
//! sort document and a command document depend on it, and `serde_json`'s map would sort them) and refusing duplicate
//! keys. It understands the canonical and relaxed forms of Extended JSON v2; the legacy forms (`$regex` with
//! `$options`, `$binary` with `$type`, `$date` as a bare number of milliseconds is accepted) are left to the server as
//! query operators. It is JSON, not JavaScript: keys are quoted and `ObjectId(...)` is not a value.

use ::mongodb::bson::{self, Bson, Document, oid::ObjectId, spec::BinarySubtype};
use base64::Engine as _;
use serde::de::{self, Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};

/// How a value is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    /// Every type named (`{"$numberInt":"1"}`): what a JSON Lines export holds, so it reads back exactly.
    Canonical,
    /// Plain JSON numbers for integers and finite doubles, ISO dates for 1970 to 9999: what a grid cell shows.
    Relaxed,
}

/// Layout of the written text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Layout {
    /// `{"a":1}`: export lines.
    Compact,
    /// `{"a": 1, "b": [2]}`: grid cells.
    Spaced,
    /// Two-space indentation, one member per line: an explain plan read line by line.
    Pretty,
}

/// Nesting deeper than this is written as `…`: BSON documents the server stores are at most 100 deep.
const MAX_DEPTH: usize = 128;

/// A writer that stops at a byte limit and says whether it had to.
struct Out<'a> {
    text: &'a mut String,
    limit: usize,
    cut: bool,
}

impl Out<'_> {
    fn push(&mut self, text: &str) {
        if self.cut {
            return;
        }
        if self.text.len() + text.len() > self.limit {
            let mut end = self.limit.saturating_sub(self.text.len()).min(text.len());
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            self.text.push_str(&text[..end]);
            self.text.push('…');
            self.cut = true;
        } else {
            self.text.push_str(text);
        }
    }
}

/// Write `value` to `out` in `mode`, at most `limit` bytes before a closing `…`. Returns false when the text was cut.
pub(crate) fn write(value: &Bson, mode: Mode, layout: Layout, out: &mut String, limit: usize) -> bool {
    let mut out = Out { text: out, limit, cut: false };
    value_to(value, mode, layout, 0, &mut out);
    !out.cut
}

/// The whole text of `value` without a limit (exports and explain plans, which are bounded elsewhere).
pub(crate) fn text(value: &Bson, mode: Mode, layout: Layout) -> String {
    let mut out = String::new();
    write(value, mode, layout, &mut out, usize::MAX);
    out
}

/// A document's whole text.
pub(crate) fn document_text(document: &Document, mode: Mode, layout: Layout) -> String {
    let mut text = String::new();
    let mut out = Out { text: &mut text, limit: usize::MAX, cut: false };
    document_to(document.iter(), mode, layout, 0, &mut out);
    text
}

fn quoted(text: &str) -> String {
    // A `&str` always serializes; JSON escapes quotes, backslashes and control characters.
    serde_json::to_string(text).unwrap_or_default()
}

fn newline(layout: Layout, depth: usize, out: &mut Out<'_>) {
    if layout == Layout::Pretty {
        out.push("\n");
        out.push(&"  ".repeat(depth));
    }
}

fn separator(layout: Layout, out: &mut Out<'_>) {
    out.push(if layout == Layout::Spaced { ", " } else { "," });
}

fn colon(layout: Layout, out: &mut Out<'_>) {
    out.push(if layout == Layout::Compact { ":" } else { ": " });
}

fn document_to<'a>(entries: impl Iterator<Item = (&'a String, &'a Bson)>, mode: Mode, layout: Layout, depth: usize, out: &mut Out<'_>) {
    if depth >= MAX_DEPTH {
        out.push("…");
        return;
    }
    out.push("{");
    let mut empty = true;
    for (index, (key, value)) in entries.enumerate() {
        if index > 0 {
            separator(layout, out);
        }
        newline(layout, depth + 1, out);
        out.push(&quoted(key));
        colon(layout, out);
        value_to(value, mode, layout, depth + 1, out);
        empty = false;
        if out.cut {
            return;
        }
    }
    if !empty {
        newline(layout, depth, out);
    }
    out.push("}");
}

/// A wrapper object such as `{"$oid":"…"}`: the same in every layout but compact inside, so a cell stays short.
fn wrapper(name: &str, inner: &str, layout: Layout, out: &mut Out<'_>) {
    out.push("{");
    out.push(&quoted(name));
    colon(if layout == Layout::Pretty { Layout::Spaced } else { layout }, out);
    out.push(inner);
    out.push("}");
}

fn value_to(value: &Bson, mode: Mode, layout: Layout, depth: usize, out: &mut Out<'_>) {
    let canonical = mode == Mode::Canonical;
    match value {
        Bson::Double(number) => {
            let text = double_text(*number);
            if canonical || !number.is_finite() {
                wrapper("$numberDouble", &quoted(&text), layout, out);
            } else {
                out.push(&text);
            }
        }
        Bson::String(text) => out.push(&quoted(text)),
        Bson::Array(items) => {
            if depth >= MAX_DEPTH {
                out.push("…");
                return;
            }
            out.push("[");
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    separator(layout, out);
                }
                newline(layout, depth + 1, out);
                value_to(item, mode, layout, depth + 1, out);
                if out.cut {
                    return;
                }
            }
            if !items.is_empty() {
                newline(layout, depth, out);
            }
            out.push("]");
        }
        Bson::Document(document) => document_to(document.iter(), mode, layout, depth, out),
        Bson::Boolean(value) => out.push(if *value { "true" } else { "false" }),
        Bson::Null => out.push("null"),
        Bson::RegularExpression(regex) => {
            // The options are written in alphabetical order, as the specification requires.
            let mut options: Vec<char> = regex.options.as_str().chars().collect();
            options.sort_unstable();
            let options: String = options.into_iter().collect();
            let inner = format!("{{\"pattern\":{},\"options\":{}}}", quoted(regex.pattern.as_str()), quoted(&options));
            wrapper("$regularExpression", &inner, layout, out);
        }
        Bson::JavaScriptCode(code) => wrapper("$code", &quoted(code), layout, out),
        Bson::JavaScriptCodeWithScope(code) => {
            out.push("{\"$code\":");
            out.push(&quoted(&code.code));
            out.push(",\"$scope\":");
            document_to(code.scope.iter(), mode, Layout::Compact, depth + 1, out);
            out.push("}");
        }
        Bson::Int32(number) => {
            if canonical {
                wrapper("$numberInt", &quoted(&number.to_string()), layout, out);
            } else {
                out.push(&number.to_string());
            }
        }
        Bson::Int64(number) => {
            if canonical {
                wrapper("$numberLong", &quoted(&number.to_string()), layout, out);
            } else {
                out.push(&number.to_string());
            }
        }
        Bson::Timestamp(timestamp) => {
            wrapper("$timestamp", &format!("{{\"t\":{},\"i\":{}}}", timestamp.time, timestamp.increment), layout, out);
        }
        Bson::Binary(binary) => {
            let inner = format!(
                "{{\"base64\":{},\"subType\":\"{:02x}\"}}",
                quoted(&base64::engine::general_purpose::STANDARD.encode(&binary.bytes)),
                u8::from(binary.subtype)
            );
            wrapper("$binary", &inner, layout, out);
        }
        Bson::ObjectId(id) => wrapper("$oid", &quoted(&id.to_hex()), layout, out),
        Bson::DateTime(date) => {
            let millis = date.timestamp_millis();
            match iso_date(millis) {
                Some(iso) if !canonical => wrapper("$date", &quoted(&iso), layout, out),
                _ => wrapper("$date", &format!("{{\"$numberLong\":{}}}", quoted(&millis.to_string())), layout, out),
            }
        }
        Bson::Symbol(symbol) => wrapper("$symbol", &quoted(symbol), layout, out),
        // `Decimal128`'s own text is the specification's: exact digits and exponent, `Infinity`, `NaN`.
        Bson::Decimal128(decimal) => wrapper("$numberDecimal", &quoted(&decimal.to_string()), layout, out),
        Bson::Undefined => out.push("{\"$undefined\":true}"),
        Bson::MaxKey => out.push("{\"$maxKey\":1}"),
        Bson::MinKey => out.push("{\"$minKey\":1}"),
        // Deprecated and never written by current servers; its fields are private, so the crate writes it.
        Bson::DbPointer(_) => out.push(&serde_json::to_string(value).unwrap_or_else(|_| "{\"$dbPointer\":null}".into())),
    }
}

/// A double's exact text: the shortest digits that read back as the same value, with `.0` on whole numbers so the
/// type stays visible, an exponent (`1.5E+300`) outside 1e-4 to 1e15, and the specification's names for the rest.
pub(crate) fn double_text(number: f64) -> String {
    if number.is_nan() {
        return "NaN".into();
    }
    if number.is_infinite() {
        return if number > 0.0 { "Infinity".into() } else { "-Infinity".into() };
    }
    let magnitude = number.abs();
    if number == 0.0 || (1e-4..1e15).contains(&magnitude) {
        let text = format!("{number}");
        return if text.contains(['.', 'e', 'E', 'N', 'i']) { text } else { format!("{text}.0") };
    }
    // `{:e}` writes `1.5e300` and `1e-5`: the specification's examples write `1.5E+300` and `1.0E-5`.
    let text = format!("{number:e}");
    let (mantissa, exponent) = text.split_once('e').unwrap_or((&text, "0"));
    let mantissa = if mantissa.contains('.') { mantissa.to_owned() } else { format!("{mantissa}.0") };
    let exponent = if exponent.starts_with('-') { exponent.to_owned() } else { format!("+{exponent}") };
    format!("{mantissa}E{exponent}")
}

/// Milliseconds since the epoch as relaxed Extended JSON writes them: `1970-01-01T00:00:00.000Z` to the end of year
/// 9999, and nothing outside that range (relaxed mode then writes the canonical form).
pub(crate) fn iso_date(millis: i64) -> Option<String> {
    const LAST: i64 = 253_402_300_799_999; // 9999-12-31T23:59:59.999Z
    if !(0..=LAST).contains(&millis) {
        return None;
    }
    let days = millis.div_euclid(86_400_000);
    let rest = millis.rem_euclid(86_400_000);
    let (year, month, day) = crate::values::civil_from_days(i128::from(days));
    let (hours, minutes, seconds, milli) = (rest / 3_600_000, rest / 60_000 % 60, rest / 1000 % 60, rest % 1000);
    Some(format!("{year:04}-{month:02}-{day:02}T{hours:02}:{minutes:02}:{seconds:02}.{milli:03}Z"))
}

/// The BSON type name a value has, as `$type` names it.
pub(crate) fn type_name(value: &Bson) -> &'static str {
    match value {
        Bson::Double(_) => "double",
        Bson::String(_) => "string",
        Bson::Array(_) => "array",
        Bson::Document(_) => "object",
        Bson::Boolean(_) => "bool",
        Bson::Null => "null",
        Bson::RegularExpression(_) => "regex",
        Bson::JavaScriptCode(_) => "javascript",
        Bson::JavaScriptCodeWithScope(_) => "javascriptWithScope",
        Bson::Int32(_) => "int",
        Bson::Int64(_) => "long",
        Bson::Timestamp(_) => "timestamp",
        Bson::Binary(_) => "binData",
        Bson::ObjectId(_) => "objectId",
        Bson::DateTime(_) => "date",
        Bson::Symbol(_) => "symbol",
        Bson::Decimal128(_) => "decimal",
        Bson::Undefined => "undefined",
        Bson::MaxKey => "maxKey",
        Bson::MinKey => "minKey",
        Bson::DbPointer(_) => "dbPointer",
    }
}

/// Why a JSON text was not read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParseError;

/// JSON as typed, with the order of object keys kept.
#[derive(Debug, Clone, PartialEq)]
enum Json {
    Null,
    Bool(bool),
    Integer(i64),
    Float(f64),
    Text(String),
    Array(Vec<Json>),
    Object(Vec<(String, Json)>),
}

impl<'de> Deserialize<'de> for Json {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct JsonVisitor;
        impl<'de> Visitor<'de> for JsonVisitor {
            type Value = Json;
            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("JSON")
            }
            fn visit_unit<E>(self) -> Result<Json, E> {
                Ok(Json::Null)
            }
            fn visit_bool<E>(self, value: bool) -> Result<Json, E> {
                Ok(Json::Bool(value))
            }
            fn visit_i64<E>(self, value: i64) -> Result<Json, E> {
                Ok(Json::Integer(value))
            }
            fn visit_u64<E: de::Error>(self, value: u64) -> Result<Json, E> {
                // A whole number past `i64` has no exact BSON integer; `$numberDecimal` holds it.
                i64::try_from(value).map(Json::Integer).map_err(|_| E::custom("integer out of range"))
            }
            fn visit_f64<E: de::Error>(self, value: f64) -> Result<Json, E> {
                if value.is_finite() { Ok(Json::Float(value)) } else { Err(E::custom("number out of range")) }
            }
            fn visit_str<E>(self, value: &str) -> Result<Json, E> {
                Ok(Json::Text(value.to_owned()))
            }
            fn visit_string<E>(self, value: String) -> Result<Json, E> {
                Ok(Json::Text(value))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Json, A::Error> {
                let mut items = Vec::new();
                while let Some(item) = seq.next_element()? {
                    items.push(item);
                }
                Ok(Json::Array(items))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Json, A::Error> {
                let mut entries: Vec<(String, Json)> = Vec::new();
                while let Some((key, value)) = map.next_entry::<String, Json>()? {
                    // A repeated key would silently keep one of the two in BSON: refused, as the app's JSON is.
                    if entries.iter().any(|(seen, _)| *seen == key) {
                        return Err(de::Error::custom("duplicate key"));
                    }
                    entries.push((key, value));
                }
                Ok(Json::Object(entries))
            }
        }
        deserializer.deserialize_any(JsonVisitor)
    }
}

fn parse_json(text: &str) -> Result<Json, ParseError> {
    let mut deserializer = serde_json::Deserializer::from_str(text);
    let value = Json::deserialize(&mut deserializer).map_err(|_| ParseError)?;
    deserializer.end().map_err(|_| ParseError)?;
    Ok(value)
}

/// A JSON text that must be one object, as a BSON document.
pub(crate) fn parse_document(text: &str) -> Result<Document, ParseError> {
    match to_bson(parse_json(text)?)? {
        Bson::Document(document) => Ok(document),
        _ => Err(ParseError),
    }
}

/// A JSON text that must be an array, as BSON values: a console method's arguments.
pub(crate) fn parse_array(text: &str) -> Result<Vec<Bson>, ParseError> {
    match to_bson(parse_json(text)?)? {
        Bson::Array(items) => Ok(items),
        _ => Err(ParseError),
    }
}

/// Any JSON value, as BSON: a keyset cursor's `_id`.
pub(crate) fn parse_value(text: &str) -> Result<Bson, ParseError> {
    to_bson(parse_json(text)?)
}

fn to_bson(json: Json) -> Result<Bson, ParseError> {
    Ok(match json {
        Json::Null => Bson::Null,
        Json::Bool(value) => Bson::Boolean(value),
        // Relaxed Extended JSON: a whole number is an `int` when it fits, else a `long`.
        Json::Integer(value) => i32::try_from(value).map_or(Bson::Int64(value), Bson::Int32),
        Json::Float(value) => Bson::Double(value),
        Json::Text(text) => Bson::String(text),
        Json::Array(items) => Bson::Array(items.into_iter().map(to_bson).collect::<Result<_, _>>()?),
        Json::Object(entries) => match wrapped(&entries)? {
            Some(value) => value,
            None => {
                let mut document = Document::new();
                for (key, value) in entries {
                    document.insert(key, to_bson(value)?);
                }
                Bson::Document(document)
            }
        },
    })
}

fn text_of(json: &Json) -> Result<&str, ParseError> {
    if let Json::Text(text) = json { Ok(text) } else { Err(ParseError) }
}

/// The typed value an Extended JSON wrapper object stands for, or `None` for an ordinary document (whose `$` keys are
/// then query operators). A wrapper must have exactly its own keys.
fn wrapped(entries: &[(String, Json)]) -> Result<Option<Bson>, ParseError> {
    let keys: Vec<&str> = entries.iter().map(|(key, _)| key.as_str()).collect();
    let first = |name: &str| entries.iter().find(|(key, _)| key == name).map(|(_, value)| value).ok_or(ParseError);
    Ok(Some(match keys.as_slice() {
        ["$oid"] => Bson::ObjectId(object_id(text_of(first("$oid")?)?)?),
        ["$symbol"] => Bson::Symbol(text_of(first("$symbol")?)?.to_owned()),
        ["$numberInt"] => Bson::Int32(strict_integer(text_of(first("$numberInt")?)?)?.try_into().map_err(|_| ParseError)?),
        ["$numberLong"] => Bson::Int64(strict_integer(text_of(first("$numberLong")?)?)?),
        ["$numberDouble"] => Bson::Double(double(text_of(first("$numberDouble")?)?)?),
        ["$numberDecimal"] => Bson::Decimal128(text_of(first("$numberDecimal")?)?.parse().map_err(|_| ParseError)?),
        ["$binary"] => {
            let Json::Object(inner) = first("$binary")? else { return Err(ParseError) };
            let mut base64 = None;
            let mut subtype = None;
            for (key, value) in inner {
                match key.as_str() {
                    "base64" if base64.is_none() => base64 = Some(text_of(value)?),
                    "subType" if subtype.is_none() => subtype = Some(text_of(value)?),
                    _ => return Err(ParseError),
                }
            }
            let (Some(base64), Some(subtype)) = (base64, subtype) else { return Err(ParseError) };
            if subtype.is_empty() || subtype.len() > 2 || !subtype.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Err(ParseError);
            }
            let bytes = base64::engine::general_purpose::STANDARD.decode(base64).map_err(|_| ParseError)?;
            let subtype = BinarySubtype::from(u8::from_str_radix(subtype, 16).map_err(|_| ParseError)?);
            Bson::Binary(bson::Binary { subtype, bytes })
        }
        ["$uuid"] => {
            let text = text_of(first("$uuid")?)?;
            let groups: Vec<&str> = text.split('-').collect();
            let lengths: Vec<usize> = groups.iter().map(|group| group.len()).collect();
            if lengths != [8, 4, 4, 4, 12] || !groups.iter().all(|group| group.bytes().all(|byte| byte.is_ascii_hexdigit())) {
                return Err(ParseError);
            }
            let hex: String = groups.concat();
            let bytes = (0..16).map(|index| u8::from_str_radix(&hex[index * 2..index * 2 + 2], 16).map_err(|_| ParseError)).collect::<Result<_, _>>()?;
            Bson::Binary(bson::Binary { subtype: BinarySubtype::Uuid, bytes })
        }
        ["$code"] => Bson::JavaScriptCode(text_of(first("$code")?)?.to_owned()),
        ["$code", "$scope"] | ["$scope", "$code"] => {
            let Bson::Document(scope) = to_bson(first("$scope")?.clone())? else { return Err(ParseError) };
            Bson::JavaScriptCodeWithScope(bson::JavaScriptCodeWithScope { code: text_of(first("$code")?)?.to_owned(), scope })
        }
        ["$timestamp"] => {
            let Json::Object(inner) = first("$timestamp")? else { return Err(ParseError) };
            let part = |name: &str| match inner.iter().find(|(key, _)| key == name).map(|(_, value)| value) {
                Some(Json::Integer(value)) => u32::try_from(*value).map_err(|_| ParseError),
                _ => Err(ParseError),
            };
            if inner.len() != 2 {
                return Err(ParseError);
            }
            Bson::Timestamp(bson::Timestamp { time: part("t")?, increment: part("i")? })
        }
        ["$regularExpression"] => {
            let Json::Object(inner) = first("$regularExpression")? else { return Err(ParseError) };
            let part = |name: &str| inner.iter().find(|(key, _)| key == name).map(|(_, value)| value).ok_or(ParseError).and_then(text_of);
            if inner.len() != 2 {
                return Err(ParseError);
            }
            let (pattern, options) = (part("pattern")?, part("options")?);
            if !options.chars().all(|char| matches!(char, 'i' | 'l' | 'm' | 's' | 'u' | 'x')) {
                return Err(ParseError);
            }
            let mut sorted: Vec<char> = options.chars().collect();
            sorted.sort_unstable();
            let options: String = sorted.into_iter().collect();
            Bson::RegularExpression(bson::Regex {
                pattern: pattern.to_owned().try_into().map_err(|_| ParseError)?,
                options: options.try_into().map_err(|_| ParseError)?,
            })
        }
        ["$date"] => Bson::DateTime(bson::DateTime::from_millis(match first("$date")? {
            Json::Text(iso) => parse_iso_date(iso)?,
            Json::Integer(millis) => *millis,
            Json::Object(inner) => match inner.as_slice() {
                [(key, Json::Text(millis))] if key == "$numberLong" => strict_integer(millis)?,
                _ => return Err(ParseError),
            },
            _ => return Err(ParseError),
        })),
        ["$minKey"] if first("$minKey")? == &Json::Integer(1) => Bson::MinKey,
        ["$maxKey"] if first("$maxKey")? == &Json::Integer(1) => Bson::MaxKey,
        ["$undefined"] if first("$undefined")? == &Json::Bool(true) => Bson::Undefined,
        // Any other `$` key, alone or not, belongs to an ordinary document: a query operator such as `$gt`.
        _ => return Ok(None),
    }))
}

fn object_id(text: &str) -> Result<ObjectId, ParseError> {
    if text.len() != 24 || !text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(ParseError);
    }
    ObjectId::parse_str(text).map_err(|_| ParseError)
}

/// An integer's text as Extended JSON writes it: an optional `-` and decimal digits, nothing else.
fn strict_integer(text: &str) -> Result<i64, ParseError> {
    let digits = text.strip_prefix('-').unwrap_or(text);
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(ParseError);
    }
    text.parse().map_err(|_| ParseError)
}

fn double(text: &str) -> Result<f64, ParseError> {
    match text {
        "Infinity" => Ok(f64::INFINITY),
        "-Infinity" => Ok(f64::NEG_INFINITY),
        "NaN" => Ok(f64::NAN),
        // Rust also reads `inf` and `nan`, which are not Extended JSON.
        text if text.bytes().all(|byte| byte.is_ascii_digit() || matches!(byte, b'-' | b'+' | b'.' | b'e' | b'E')) => text.parse().map_err(|_| ParseError),
        _ => Err(ParseError),
    }
}

/// An ISO-8601 date and time with a zone: `YYYY-MM-DDTHH:MM:SS`, optional fraction (milliseconds kept), then `Z` or
/// `±HH:MM` (or `±HHMM`). Milliseconds since the epoch.
pub(crate) fn parse_iso_date(text: &str) -> Result<i64, ParseError> {
    let bytes = text.as_bytes();
    let number = |range: std::ops::Range<usize>| -> Result<i64, ParseError> {
        let part = bytes.get(range).ok_or(ParseError)?;
        if part.iter().all(u8::is_ascii_digit) { std::str::from_utf8(part).map_err(|_| ParseError)?.parse().map_err(|_| ParseError) } else { Err(ParseError) }
    };
    if bytes.len() < 20 || bytes[4] != b'-' || bytes[7] != b'-' || bytes[10] != b'T' || bytes[13] != b':' || bytes[16] != b':' {
        return Err(ParseError);
    }
    let (year, month, day) = (number(0..4)?, number(5..7)?, number(8..10)?);
    let (hour, minute, second) = (number(11..13)?, number(14..16)?, number(17..19)?);
    let mut at = 19;
    let mut millis = 0;
    if bytes.get(at) == Some(&b'.') {
        let start = at + 1;
        let mut end = start;
        while bytes.get(end).is_some_and(u8::is_ascii_digit) {
            end += 1;
        }
        if end == start {
            return Err(ParseError);
        }
        // Digits past milliseconds are dropped: a BSON date holds milliseconds.
        let digits = &text[start..end.min(start + 3)];
        millis = digits.parse::<i64>().map_err(|_| ParseError)? * 10_i64.pow(3 - digits.len() as u32);
        at = end;
    }
    let offset = match &text[at..] {
        "Z" => 0,
        zone => {
            let sign = match zone.as_bytes().first() {
                Some(b'+') => 1,
                Some(b'-') => -1,
                _ => return Err(ParseError),
            };
            let digits: String = zone[1..].chars().filter(|char| *char != ':').collect();
            if digits.len() != 4 || !(zone.len() == 5 || zone.len() == 6 && zone.as_bytes()[3] == b':') {
                return Err(ParseError);
            }
            let (hours, minutes) = (digits[..2].parse::<i64>().map_err(|_| ParseError)?, digits[2..].parse::<i64>().map_err(|_| ParseError)?);
            if hours > 23 || minutes > 59 {
                return Err(ParseError);
            }
            sign * (hours * 60 + minutes) * 60_000
        }
    };
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let month_days = [31, if leap { 29 } else { 28 }, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    if !(1..=12).contains(&month) || day < 1 || day > month_days[(month - 1) as usize] || hour > 23 || minute > 59 || second > 59 {
        return Err(ParseError);
    }
    let days = days_from_civil(year, month, day);
    let millis = ((days * 24 + hour) * 60 + minute) * 60_000 + second * 1000 + millis - offset;
    Ok(millis)
}

/// Days since 1970-01-01 of a proleptic Gregorian date (Howard Hinnant's `days_from_civil`).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let day_of_year = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// A value's text for a keyset cursor: canonical and compact, so it reads back as exactly the same value.
pub(crate) fn cursor_text(value: &Bson) -> String {
    text(value, Mode::Canonical, Layout::Compact)
}

/// For tests and messages: `{"a": 1}` in relaxed, spaced form.
#[cfg(test)]
pub(crate) fn relaxed(value: &Bson) -> String {
    text(value, Mode::Relaxed, Layout::Spaced)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ::mongodb::bson::{Decimal128, doc};

    fn canonical(value: &Bson) -> String {
        text(value, Mode::Canonical, Layout::Compact)
    }

    fn decimal(bytes_hex: &str) -> Bson {
        // The corpus writes the 16 bytes as they are stored (little endian).
        let mut bytes = [0u8; 16];
        for (index, byte) in bytes.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&bytes_hex[index * 2..index * 2 + 2], 16).unwrap();
        }
        Bson::Decimal128(Decimal128::from_bytes(bytes))
    }

    /// Every BSON type in both modes, with the values the specification's corpus uses where it has them.
    #[test]
    fn every_type_is_written_exactly() {
        let cases: Vec<(Bson, &str, &str)> = vec![
            (Bson::Int32(i32::MIN), r#"{"$numberInt":"-2147483648"}"#, "-2147483648"),
            (Bson::Int32(i32::MAX), r#"{"$numberInt":"2147483647"}"#, "2147483647"),
            (Bson::Int64(i64::MIN), r#"{"$numberLong":"-9223372036854775808"}"#, "-9223372036854775808"),
            (Bson::Int64(i64::MAX), r#"{"$numberLong":"9223372036854775807"}"#, "9223372036854775807"),
            // 2^53 + 1 has no f64: it must never be read as one.
            (Bson::Int64(9_007_199_254_740_993), r#"{"$numberLong":"9007199254740993"}"#, "9007199254740993"),
            (Bson::Double(1.0), r#"{"$numberDouble":"1.0"}"#, "1.0"),
            (Bson::Double(-0.0), r#"{"$numberDouble":"-0.0"}"#, "-0.0"),
            (Bson::Double(1.0001220703125), r#"{"$numberDouble":"1.0001220703125"}"#, "1.0001220703125"),
            (Bson::Double(1.2345678921232e18), r#"{"$numberDouble":"1.2345678921232E+18"}"#, "1.2345678921232E+18"),
            (Bson::Double(-1.2345678921232e-18), r#"{"$numberDouble":"-1.2345678921232E-18"}"#, "-1.2345678921232E-18"),
            (Bson::Double(0.1), r#"{"$numberDouble":"0.1"}"#, "0.1"),
            (Bson::Double(f64::INFINITY), r#"{"$numberDouble":"Infinity"}"#, r#"{"$numberDouble": "Infinity"}"#),
            (Bson::Double(f64::NEG_INFINITY), r#"{"$numberDouble":"-Infinity"}"#, r#"{"$numberDouble": "-Infinity"}"#),
            (Bson::Double(f64::NAN), r#"{"$numberDouble":"NaN"}"#, r#"{"$numberDouble": "NaN"}"#),
            (Bson::String("é\"\\\n\u{1}".into()), r#""é\"\\\n\u0001""#, r#""é\"\\\n\u0001""#),
            (Bson::Boolean(true), "true", "true"),
            (Bson::Null, "null", "null"),
            (
                Bson::ObjectId(ObjectId::parse_str("56e1fc72e0c917e9c4714161").unwrap()),
                r#"{"$oid":"56e1fc72e0c917e9c4714161"}"#,
                r#"{"$oid": "56e1fc72e0c917e9c4714161"}"#,
            ),
            (Bson::DateTime(bson::DateTime::from_millis(0)), r#"{"$date":{"$numberLong":"0"}}"#, r#"{"$date": "1970-01-01T00:00:00.000Z"}"#),
            (
                Bson::DateTime(bson::DateTime::from_millis(1_356_351_330_501)),
                r#"{"$date":{"$numberLong":"1356351330501"}}"#,
                r#"{"$date": "2012-12-24T12:15:30.501Z"}"#,
            ),
            // Before 1970 relaxed mode keeps the milliseconds.
            (
                Bson::DateTime(bson::DateTime::from_millis(-284_643_869_501)),
                r#"{"$date":{"$numberLong":"-284643869501"}}"#,
                r#"{"$date": {"$numberLong":"-284643869501"}}"#,
            ),
            (
                Bson::DateTime(bson::DateTime::from_millis(253_402_300_800_000)),
                r#"{"$date":{"$numberLong":"253402300800000"}}"#,
                r#"{"$date": {"$numberLong":"253402300800000"}}"#,
            ),
            (
                Bson::Binary(bson::Binary {
                    subtype: BinarySubtype::Uuid,
                    bytes: vec![0x73, 0xff, 0xd2, 0x64, 0x44, 0xb3, 0x4c, 0x69, 0x90, 0xe8, 0xe7, 0xd1, 0xdf, 0xc0, 0x35, 0xd4],
                }),
                r#"{"$binary":{"base64":"c//SZESzTGmQ6OfR38A11A==","subType":"04"}}"#,
                r#"{"$binary": {"base64":"c//SZESzTGmQ6OfR38A11A==","subType":"04"}}"#,
            ),
            (
                Bson::Binary(bson::Binary { subtype: BinarySubtype::UserDefined(0x80), bytes: vec![0xff] }),
                r#"{"$binary":{"base64":"/w==","subType":"80"}}"#,
                r#"{"$binary": {"base64":"/w==","subType":"80"}}"#,
            ),
            (
                Bson::Binary(bson::Binary { subtype: BinarySubtype::Generic, bytes: Vec::new() }),
                r#"{"$binary":{"base64":"","subType":"00"}}"#,
                r#"{"$binary": {"base64":"","subType":"00"}}"#,
            ),
            (
                Bson::Timestamp(bson::Timestamp { time: u32::MAX, increment: 4_294_967_295 }),
                r#"{"$timestamp":{"t":4294967295,"i":4294967295}}"#,
                r#"{"$timestamp": {"t":4294967295,"i":4294967295}}"#,
            ),
            (
                Bson::RegularExpression(bson::Regex { pattern: "^a\"b".to_owned().try_into().unwrap(), options: "xi".to_owned().try_into().unwrap() }),
                r#"{"$regularExpression":{"pattern":"^a\"b","options":"ix"}}"#,
                r#"{"$regularExpression": {"pattern":"^a\"b","options":"ix"}}"#,
            ),
            (Bson::JavaScriptCode("x".into()), r#"{"$code":"x"}"#, r#"{"$code": "x"}"#),
            (
                Bson::JavaScriptCodeWithScope(bson::JavaScriptCodeWithScope { code: "x".into(), scope: doc! {"a": 1} }),
                r#"{"$code":"x","$scope":{"a":{"$numberInt":"1"}}}"#,
                r#"{"$code":"x","$scope":{"a":1}}"#,
            ),
            (Bson::Symbol("s".into()), r#"{"$symbol":"s"}"#, r#"{"$symbol": "s"}"#),
            (Bson::Undefined, r#"{"$undefined":true}"#, r#"{"$undefined":true}"#),
            (Bson::MinKey, r#"{"$minKey":1}"#, r#"{"$minKey":1}"#),
            (Bson::MaxKey, r#"{"$maxKey":1}"#, r#"{"$maxKey":1}"#),
            (
                Bson::Document(doc! {"b": 1_i64, "a": [1.5, {"c": Bson::Null}]}),
                r#"{"b":{"$numberLong":"1"},"a":[{"$numberDouble":"1.5"},{"c":null}]}"#,
                r#"{"b": 1, "a": [1.5, {"c": null}]}"#,
            ),
        ];
        for (value, canonical_text, relaxed_text) in cases {
            assert_eq!(canonical(&value), canonical_text, "{value:?}");
            assert_eq!(relaxed(&value), relaxed_text, "{value:?}");
            // Canonical text reads back as the same value (NaN compares by its text).
            let back = parse_value(canonical_text).unwrap();
            assert_eq!(canonical(&back), canonical_text, "{value:?}");
        }
    }

    /// `Decimal128` from the specification's corpus (`decimal128-1.json` and friends), bytes as stored.
    #[test]
    fn decimal128_is_written_from_its_digits() {
        for (bytes, text) in [
            ("00000000000000000000000000003E30", "0.0"),
            ("01000000000000000000000000003E30", "0.1"),
            ("F2AF967ED05C82DE3297FF6FDE3C4030", "1234567890123456789012345678901234"),
            ("FFFFFFFF638E8D37C087ADBE09EDFF5F", "9.999999999999999999999999999999999E+6144"),
            ("01000000000000000000000000000000", "1E-6176"),
            ("01000000000000000000000000000080", "-1E-6176"),
            ("00000000000000000000000000000078", "Infinity"),
            ("000000000000000000000000000000F8", "-Infinity"),
            ("0000000000000000000000000000007C", "NaN"),
            ("0A000000000000000000000000003230", "0.0000010"),
            ("00000000000000000000000000004630", "0E+3"),
        ] {
            let value = decimal(bytes);
            assert_eq!(canonical(&value), format!(r#"{{"$numberDecimal":"{text}"}}"#), "{bytes}");
            assert_eq!(canonical(&parse_value(&canonical(&value)).unwrap()), canonical(&value), "{text}");
        }
    }

    #[test]
    fn cells_are_cut_at_a_character() {
        let value = Bson::String("ç".repeat(100));
        let mut out = String::new();
        assert!(!write(&value, Mode::Relaxed, Layout::Spaced, &mut out, 10));
        assert!(out.ends_with('…') && out.len() <= 10 + '…'.len_utf8(), "{out}");
        let mut whole = String::new();
        assert!(write(&Bson::Int32(1), Mode::Relaxed, Layout::Spaced, &mut whole, 10));
        assert_eq!(whole, "1");
        let pretty = text(&Bson::Document(doc! {"a": [1, 2], "b": {}}), Mode::Relaxed, Layout::Pretty);
        assert_eq!(pretty, "{\n  \"a\": [\n    1,\n    2\n  ],\n  \"b\": {}\n}");
    }

    #[test]
    fn json_is_read_in_order_with_extended_types() {
        let document = parse_document(r#"{"z": 1, "a": {"$gt": 2147483648}, "d": {"$date": "1969-12-31T23:59:59.999Z"}, "n": 1.5, "e": []}"#).unwrap();
        assert_eq!(document.keys().collect::<Vec<_>>(), ["z", "a", "d", "n", "e"]);
        assert_eq!(document.get("z"), Some(&Bson::Int32(1)));
        assert_eq!(document.get_document("a").unwrap().get("$gt"), Some(&Bson::Int64(2_147_483_648)));
        assert_eq!(document.get("d"), Some(&Bson::DateTime(bson::DateTime::from_millis(-1))));
        assert_eq!(document.get("n"), Some(&Bson::Double(1.5)));
        // Query operators stay ordinary keys; a wrapper with other keys is an ordinary document.
        let filter = parse_document(r#"{"name": {"$regex": "^A", "$options": "i"}, "x": {"$oid": "56e1fc72e0c917e9c4714161", "y": 1}}"#).unwrap();
        assert_eq!(filter.get_document("name").unwrap().keys().collect::<Vec<_>>(), ["$regex", "$options"]);
        assert!(filter.get_document("x").is_ok());
        assert_eq!(
            parse_value(r#"{"$uuid": "73ffd264-44b3-4c69-90e8-e7d1dfc035d4"}"#).unwrap(),
            Bson::Binary(bson::Binary {
                subtype: BinarySubtype::Uuid,
                bytes: vec![0x73, 0xff, 0xd2, 0x64, 0x44, 0xb3, 0x4c, 0x69, 0x90, 0xe8, 0xe7, 0xd1, 0xdf, 0xc0, 0x35, 0xd4]
            })
        );
        assert_eq!(parse_value(r#"{"$date": "2012-12-24T15:15:30.501+03:00"}"#).unwrap(), Bson::DateTime(bson::DateTime::from_millis(1_356_351_330_501)));
        assert_eq!(parse_value(r#"{"$date": {"$numberLong": "-62135596800000"}}"#).unwrap(), Bson::DateTime(bson::DateTime::from_millis(-62_135_596_800_000)));
        assert_eq!(parse_iso_date("0001-01-01T00:00:00Z"), Ok(-62_135_596_800_000));
        for bad in [
            r#"{"a": 1, "a": 2}"#,
            r#"{"a": 18446744073709551615}"#,
            r#"{"a": 1e400}"#,
            r#"{a: 1}"#,
            r#"{"a": ObjectId("56e1fc72e0c917e9c4714161")}"#,
            r#"{"$oid": "zz"}"#,
            r#"{"$numberInt": "2147483648"}"#,
            r#"{"$numberLong": "1.5"}"#,
            r#"{"$numberLong": 1}"#,
            r#"{"$numberDouble": "inf"}"#,
            r#"{"$numberDecimal": "x"}"#,
            r#"{"$binary": {"base64": "!", "subType": "00"}}"#,
            r#"{"$binary": {"base64": "", "subType": "000"}}"#,
            r#"{"$timestamp": {"t": -1, "i": 0}}"#,
            r#"{"$regularExpression": {"pattern": "a", "options": "q"}}"#,
            r#"{"$date": "2024-02-30T00:00:00Z"}"#,
            r#"{"$date": "2024-01-01T00:00:00"}"#,
            r#"{"$uuid": "73ffd26444b34c6990e8e7d1dfc035d4"}"#,
            "[1]",
            "{} {}",
        ] {
            assert!(parse_document(bad).is_err(), "{bad}");
        }
        assert_eq!(parse_array("[1, \"x\"]").unwrap(), vec![Bson::Int32(1), Bson::String("x".into())]);
    }

    #[test]
    fn type_names_are_the_server_aliases() {
        assert_eq!(type_name(&Bson::Decimal128("1".parse().unwrap())), "decimal");
        assert_eq!(type_name(&Bson::Document(Document::new())), "object");
        assert_eq!(type_name(&Bson::Int64(1)), "long");
    }
}
