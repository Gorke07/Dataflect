//! Rows of ClickHouse's `JSONCompactEachRowWithNamesAndTypes` output, read without losing a value.
//!
//! The format was chosen over `RowBinaryWithNamesAndTypes` because it names every type the server has, nested ones
//! included, without a decoder per type, and it can be made exact with settings sent on every request
//! (`clickhouse.rs`): 64-bit and wider integers and decimals arrive as strings of their digits, NaN and infinities as
//! strings, and floats as the server's shortest round-trip digits. Those texts are kept as they came and never pass
//! through `f64`.
//!
//! ClickHouse does not validate UTF-8 in JSON output, so a `String` or `FixedString` holding arbitrary bytes arrives as
//! those raw bytes inside the quotes. Lines are therefore parsed here as bytes rather than with `serde_json`, which
//! would refuse them or replace them: a string value is its exact bytes, and nested values (arrays, maps, tuples and
//! `JSON` objects) are their exact text.

/// One value of a row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Json<'a> {
    Null,
    Bool(bool),
    /// A JSON number, as written.
    Number(&'a str),
    /// A string's bytes after its escapes, which need not be UTF-8.
    String(Vec<u8>),
    /// An array or object, as written.
    Nested(&'a [u8]),
}

/// The values of one line holding a JSON array, or `None` when it is not one.
pub(crate) fn row(line: &[u8]) -> Option<Vec<Json<'_>>> {
    let mut index = skip_space(line, 0);
    if line.get(index) != Some(&b'[') {
        return None;
    }
    index = skip_space(line, index + 1);
    let mut values = Vec::new();
    if line.get(index) == Some(&b']') {
        return (skip_space(line, index + 1) == line.len()).then_some(values);
    }
    loop {
        let (value, end) = value(line, index)?;
        values.push(value);
        index = skip_space(line, end);
        match line.get(index) {
            Some(b',') => index = skip_space(line, index + 1),
            Some(b']') => return (skip_space(line, index + 1) == line.len()).then_some(values),
            _ => return None,
        }
    }
}

/// The names or types line: an array of UTF-8 strings.
pub(crate) fn strings(line: &[u8]) -> Option<Vec<String>> {
    row(line)?
        .into_iter()
        .map(|value| match value {
            Json::String(bytes) => String::from_utf8(bytes).ok(),
            _ => None,
        })
        .collect()
}

fn skip_space(text: &[u8], mut index: usize) -> usize {
    while text.get(index).is_some_and(|byte| matches!(byte, b' ' | b'\t' | b'\r' | b'\n')) {
        index += 1;
    }
    index
}

/// The value starting at `index` and where it ends.
fn value(text: &[u8], index: usize) -> Option<(Json<'_>, usize)> {
    match *text.get(index)? {
        b'n' => text[index..].starts_with(b"null").then_some((Json::Null, index + 4)),
        b't' => text[index..].starts_with(b"true").then_some((Json::Bool(true), index + 4)),
        b'f' => text[index..].starts_with(b"false").then_some((Json::Bool(false), index + 5)),
        b'"' => string(text, index).map(|(bytes, end)| (Json::String(bytes), end)),
        b'[' | b'{' => nested_end(text, index).map(|end| (Json::Nested(&text[index..end]), end)),
        _ => {
            let end = number_end(text, index)?;
            Some((Json::Number(std::str::from_utf8(&text[index..end]).ok()?), end))
        }
    }
}

/// The end of the JSON number at `index` (RFC 8259 grammar).
fn number_end(text: &[u8], mut index: usize) -> Option<usize> {
    let digits = |text: &[u8], mut index: usize| {
        let start = index;
        while text.get(index).is_some_and(u8::is_ascii_digit) {
            index += 1;
        }
        (index > start).then_some(index)
    };
    if text.get(index) == Some(&b'-') {
        index += 1;
    }
    let start = index;
    index = digits(text, index)?;
    if text[start] == b'0' && index - start > 1 {
        return None;
    }
    if text.get(index) == Some(&b'.') {
        index = digits(text, index + 1)?;
    }
    if matches!(text.get(index), Some(b'e' | b'E')) {
        index += 1;
        if matches!(text.get(index), Some(b'+' | b'-')) {
            index += 1;
        }
        index = digits(text, index)?;
    }
    Some(index)
}

/// The bytes of the string starting at `index` and where it ends. Raw bytes from 0x80 up are kept as they are; raw
/// control characters are refused, as ClickHouse always escapes them.
fn string(text: &[u8], index: usize) -> Option<(Vec<u8>, usize)> {
    let mut out = Vec::new();
    let mut at = index + 1;
    loop {
        let byte = *text.get(at)?;
        match byte {
            b'"' => return Some((out, at + 1)),
            b'\\' => {
                let escape = *text.get(at + 1)?;
                at += 2;
                match escape {
                    b'"' | b'\\' | b'/' => out.push(escape),
                    b'b' => out.push(0x08),
                    b'f' => out.push(0x0c),
                    b'n' => out.push(b'\n'),
                    b'r' => out.push(b'\r'),
                    b't' => out.push(b'\t'),
                    b'u' => {
                        let first = hex4(text, at)?;
                        at += 4;
                        let code = if (0xD800..0xDC00).contains(&first) {
                            // A high surrogate needs its low half.
                            if text.get(at..at + 2) != Some(b"\\u") {
                                return None;
                            }
                            let second = hex4(text, at + 2)?;
                            if !(0xDC00..0xE000).contains(&second) {
                                return None;
                            }
                            at += 6;
                            0x10000 + ((first - 0xD800) << 10) + (second - 0xDC00)
                        } else if (0xDC00..0xE000).contains(&first) {
                            return None;
                        } else {
                            first
                        };
                        let mut buffer = [0u8; 4];
                        out.extend_from_slice(char::from_u32(code)?.encode_utf8(&mut buffer).as_bytes());
                    }
                    _ => return None,
                }
            }
            0x00..=0x1f => return None,
            _ => {
                out.push(byte);
                at += 1;
            }
        }
    }
}

fn hex4(text: &[u8], index: usize) -> Option<u32> {
    let digits = text.get(index..index + 4)?;
    if !digits.iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    u32::from_str_radix(std::str::from_utf8(digits).ok()?, 16).ok()
}

/// The end of the array or object at `index`, checking that every value inside it is well formed.
fn nested_end(text: &[u8], index: usize) -> Option<usize> {
    let close = if text[index] == b'[' { b']' } else { b'}' };
    let mut at = skip_space(text, index + 1);
    if text.get(at) == Some(&close) {
        return Some(at + 1);
    }
    loop {
        if close == b'}' {
            let (_, end) = string(text, at).filter(|_| text[at] == b'"')?;
            at = skip_space(text, end);
            if text.get(at) != Some(&b':') {
                return None;
            }
            at = skip_space(text, at + 1);
        }
        let (_, end) = value(text, at)?;
        at = skip_space(text, end);
        match text.get(at) {
            Some(b',') => at = skip_space(text, at + 1),
            Some(byte) if *byte == close => return Some(at + 1),
            _ => return None,
        }
    }
}

/// What a column's type says about how its values are written in an export.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Class {
    /// Integers of any width and decimals: digits, quoted from 64 bits up.
    Exact,
    /// Floating-point numbers: digits, or a quoted `nan`, `inf` or `-inf`.
    Float,
    Bool,
    /// Everything else: text, dates, UUIDs, addresses, enums, and nested values.
    Other,
}

/// The class of a column type, seen through `Nullable` and `LowCardinality`.
pub(crate) fn class(data_type: &str) -> Class {
    let base = unwrap_type(data_type);
    let name = base.split('(').next().unwrap_or_default();
    match name {
        "Int8" | "Int16" | "Int32" | "Int64" | "Int128" | "Int256" | "UInt8" | "UInt16" | "UInt32" | "UInt64" | "UInt128" | "UInt256" | "Decimal"
        | "Decimal32" | "Decimal64" | "Decimal128" | "Decimal256" => Class::Exact,
        "Float32" | "Float64" | "BFloat16" => Class::Float,
        "Bool" => Class::Bool,
        _ => Class::Other,
    }
}

/// The type inside any `Nullable(...)` and `LowCardinality(...)` wrappers.
pub(crate) fn unwrap_type(mut data_type: &str) -> &str {
    loop {
        let inner = ["Nullable(", "LowCardinality("].iter().find_map(|prefix| data_type.strip_prefix(prefix).and_then(|rest| rest.strip_suffix(')')));
        match inner {
            Some(inner) => data_type = inner,
            None => return data_type,
        }
    }
}

/// Whether ClickHouse can sort by a column of this type. Maps, `JSON`, `Object`, `Dynamic`, `Variant` and aggregate
/// states cannot be compared, also inside arrays or tuples, so they never join an `ORDER BY`.
pub(crate) fn orderable(data_type: &str) -> bool {
    !["Map(", "JSON", "Object(", "Dynamic", "Variant(", "AggregateFunction(", "Nothing"].iter().any(|word| data_type.contains(word))
}

/// The grid cell of a value: text as the server wrote it, a string that is not UTF-8 as binary, nested values as
/// their JSON text.
pub(crate) fn cell(value: &Json<'_>) -> crate::values::Value {
    match value {
        Json::Null => crate::values::Value { kind: "null", text: String::new() },
        Json::Bool(value) => crate::values::bounded_text(if *value { b"true" } else { b"false" }),
        Json::Number(text) => crate::values::bounded_text(text.as_bytes()),
        Json::String(bytes) if std::str::from_utf8(bytes).is_ok() => crate::values::bounded_text(bytes),
        Json::String(bytes) => crate::values::binary_preview(bytes),
        Json::Nested(text) => crate::values::bounded_text(text),
    }
}

/// A value as an export writes it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Exported<'a> {
    Null,
    Bool(bool),
    /// Exact digits of an integer, a decimal or a finite float.
    Number(&'a str),
    /// UTF-8 text, and whether a spreadsheet must be kept from reading it as a formula.
    Text(&'a str, bool),
    /// Bytes that are not UTF-8.
    Binary(&'a [u8]),
}

/// The export value of a column's value. A non-finite float, which neither JSON nor the CSV dialect can carry as a
/// number, fails the export as it does for PostgreSQL.
pub(crate) fn exported<'a>(value: &'a Json<'a>, class: Class) -> Result<Exported<'a>, ()> {
    let number = |text: &'a str| if crate::data::json_number(text) { Ok(Exported::Number(text)) } else { Err(()) };
    Ok(match (value, class) {
        (Json::Null, _) => Exported::Null,
        (Json::Bool(value), _) => Exported::Bool(*value),
        (Json::Number(text), Class::Exact | Class::Float) => number(text)?,
        (Json::String(bytes), Class::Exact | Class::Float) => number(std::str::from_utf8(bytes).map_err(|_| ())?)?,
        (Json::Number(text), _) => Exported::Text(text, false),
        (Json::String(bytes), _) => match std::str::from_utf8(bytes) {
            Ok(text) => Exported::Text(text, true),
            Err(_) => Exported::Binary(bytes),
        },
        (Json::Nested(text), _) => Exported::Text(std::str::from_utf8(text).map_err(|_| ())?, true),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_keep_every_value_exact() {
        // A real line of ClickHouse 25.8 output for the types the driver must not round (`clickhouse.rs` settings).
        let line = br#"["18446744073709551615", "a\\b\tc\"q'", "115792089237316195423570985008687907853269984665640564039457584007913129639935", "-1234567890123456789012345678.0123456789", 0.1, "2024-01-02T00:04:05.678Z", {"k":"18446744073709551615"}, [null,"-170141183460469231731687303715884105728"], {"a":1,"b":"z"}, "y", "0628ec47-f46f-4904-8646-92142f864841", "10.0.0.1", "::1", "lc", {"a":{"b":"18446744073709551615"}}, "nan", "inf", true, "ab\u0000", "\ud83d\ude00\/"]"#;
        let values = row(line).unwrap();
        assert_eq!(values.len(), 20);
        assert_eq!(values[0], Json::String(b"18446744073709551615".to_vec()));
        assert_eq!(values[1], Json::String(b"a\\b\tc\"q'".to_vec()));
        assert_eq!(values[4], Json::Number("0.1"));
        assert_eq!(values[6], Json::Nested(br#"{"k":"18446744073709551615"}"#));
        assert_eq!(values[7], Json::Nested(br#"[null,"-170141183460469231731687303715884105728"]"#));
        assert_eq!(values[17], Json::Bool(true));
        assert_eq!(values[18], Json::String(b"ab\0".to_vec()));
        assert_eq!(values[19], Json::String("😀/".as_bytes().to_vec()));
        let types = ["UInt64", "String", "UInt256", "Decimal(38, 10)", "Float64"];
        let classes: Vec<Class> = types.iter().map(|data_type| class(data_type)).collect();
        assert_eq!(classes, [Class::Exact, Class::Other, Class::Exact, Class::Exact, Class::Float]);
        assert_eq!(exported(&values[2], Class::Exact), Ok(Exported::Number("115792089237316195423570985008687907853269984665640564039457584007913129639935")));
        assert_eq!(exported(&values[3], Class::Exact), Ok(Exported::Number("-1234567890123456789012345678.0123456789")));
        assert_eq!(exported(&values[4], Class::Float), Ok(Exported::Number("0.1")));
        assert_eq!(exported(&values[15], Class::Float), Err(()));
        assert_eq!(exported(&values[16], Class::Float), Err(()));
        assert_eq!(cell(&values[0]).text, "18446744073709551615");
        assert_eq!(cell(&values[3]).text, "-1234567890123456789012345678.0123456789");
        assert_eq!(cell(&values[7]).text, r#"[null,"-170141183460469231731687303715884105728"]"#);
    }

    #[test]
    fn strings_that_are_not_utf8_stay_bytes() {
        // ClickHouse wrote `unhex('FF00')` as a raw 0xFF byte and an escaped NUL.
        let line = b"[\"\xff\\u0000\", \"\xc3\\u0000\"]";
        let values = row(line).unwrap();
        assert_eq!(values[0], Json::String(vec![0xff, 0]));
        assert_eq!(cell(&values[0]), crate::values::Value { kind: "blob", text: "ff00".into() });
        assert_eq!(exported(&values[1], Class::Other), Ok(Exported::Binary(&[0xc3, 0])));
        // Numeric text must be UTF-8 digits.
        assert_eq!(exported(&values[0], Class::Exact), Err(()));
    }

    #[test]
    fn malformed_lines_are_refused() {
        for line in [
            &b""[..],
            b"[",
            b"[1,]",
            b"[1 2]",
            b"[01]",
            b"[1.]",
            b"[-]",
            b"[\"a]",
            b"[\"\\x\"]",
            b"[\"\\ud83d\"]",
            b"[\"\\ude00\"]",
            b"[\"a\nb\"]",
            b"[{\"a\" 1}]",
            b"[{1:2}]",
            b"[[1,]]",
            b"[nul]",
            b"[1] x",
            b"{\"a\":1}",
            b"[NaN]",
        ] {
            assert_eq!(row(line), None, "{}", String::from_utf8_lossy(line));
        }
        assert_eq!(row(b" [ ] "), Some(Vec::new()));
        assert_eq!(row(b"[-0.5e-3, 1E+2, 0]").unwrap(), [Json::Number("-0.5e-3"), Json::Number("1E+2"), Json::Number("0")]);
        assert_eq!(strings(br#"["id", "DateTime64(3, 'Asia\/Istanbul')"]"#).unwrap(), ["id", "DateTime64(3, 'Asia/Istanbul')"]);
        assert_eq!(strings(b"[\"a\", 1]"), None);
    }

    #[test]
    fn types_are_classed_through_wrappers() {
        for (data_type, want) in [
            ("Nullable(Int128)", Class::Exact),
            ("LowCardinality(Nullable(UInt8))", Class::Exact),
            ("Decimal(76, 20)", Class::Exact),
            ("Nullable(Float32)", Class::Float),
            ("Bool", Class::Bool),
            ("Array(UInt64)", Class::Other),
            ("DateTime64(3, 'UTC')", Class::Other),
            ("Enum8('a' = 1)", Class::Other),
            ("Int64Extra", Class::Other),
        ] {
            assert_eq!(class(data_type), want, "{data_type}");
        }
        assert!(orderable("Array(Nullable(String))") && orderable("Tuple(a Int8, b String)") && orderable("UUID"));
        assert!(
            !orderable("Map(String, UInt64)") && !orderable("JSON") && !orderable("Array(Map(String, String))") && !orderable("AggregateFunction(sum, UInt64)")
        );
    }
}
