//! Result values as the Go driver shows them (`formatValue`, `boundedText`, `binaryPreview` in `main.go`).
//!
//! pgx's database/sql driver asks for binary results for 13 types (`databaseSQLResultFormats` in pgx v5.13
//! `stdlib/sql.go`: bool, bytea, cid, date, float4, float8, int2, int4, int8, oid, timestamp, timestamptz, xid) and
//! text for every other type, which it hands over as PostgreSQL wrote it. Of the 13, the integers, oid, cid and xid
//! print the same digits either way. The other seven print differently from PostgreSQL's text, so they are read in
//! binary here and printed as Go prints them; everything else is read as text.

use serde::Serialize;

const BOOL: u32 = 16;
const BYTEA: u32 = 17;
const FLOAT4: u32 = 700;
const FLOAT8: u32 = 701;
const DATE: u32 = 1082;
const TIMESTAMP: u32 = 1114;
const TIMESTAMPTZ: u32 = 1184;

/// The longest text shown in a cell before it is cut.
const PREVIEW_TEXT_BYTES: usize = 192;
/// The bytes of a binary value shown in a cell.
const PREVIEW_BINARY_BYTES: usize = 64;

/// The result format to request for a column type: 1 (binary) for the types printed from their value, else 0.
pub fn result_format(oid: u32) -> i16 {
    i16::from(matches!(oid, BOOL | BYTEA | FLOAT4 | FLOAT8 | DATE | TIMESTAMP | TIMESTAMPTZ))
}

/// A grid cell (`value`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Value {
    pub kind: &'static str,
    pub text: String,
}

impl Value {
    fn text(text: String) -> Self {
        Self { kind: "text", text }
    }
}

/// The cell for a raw column value read in [`result_format`]. `None` is SQL NULL. A value that cannot be decoded
/// is an error, as a failed pgx conversion is for the Go driver.
pub fn cell(oid: u32, raw: Option<&[u8]>) -> Result<Value, ()> {
    let Some(raw) = raw else { return Ok(Value { kind: "null", text: String::new() }) };
    Ok(match oid {
        BOOL => match raw {
            [0] => Value::text("false".into()),
            [1] => Value::text("true".into()),
            _ => return Err(()),
        },
        BYTEA => binary_preview(raw),
        FLOAT4 => Value::text(format_float(f64::from(f32::from_be_bytes(raw.try_into().map_err(|_| ())?)))),
        FLOAT8 => Value::text(format_float(f64::from_be_bytes(raw.try_into().map_err(|_| ())?))),
        DATE => match i32::from_be_bytes(raw.try_into().map_err(|_| ())?) {
            i32::MAX => bounded_text(b"infinity"),
            i32::MIN => bounded_text(b"-infinity"),
            days => Value::text(rfc3339(i64::from(days) * 86_400 * 1_000_000, 0)),
        },
        TIMESTAMP | TIMESTAMPTZ => match i64::from_be_bytes(raw.try_into().map_err(|_| ())?) {
            i64::MAX => bounded_text(b"infinity"),
            i64::MIN => bounded_text(b"-infinity"),
            // A timestamp without a zone reaches Go as UTC; one with a zone in the driver's local zone.
            micros if oid == TIMESTAMP => Value::text(rfc3339(micros, 0)),
            micros => Value::text(rfc3339(micros, local_offset(micros)?)),
        },
        _ => bounded_text(raw),
    })
}

/// The first 64 bytes in hex, with `…` when there are more (`binaryPreview`).
pub fn binary_preview(data: &[u8]) -> Value {
    let mut preview: String = data[..data.len().min(PREVIEW_BINARY_BYTES)].iter().map(|byte| format!("{byte:02x}")).collect();
    if data.len() > PREVIEW_BINARY_BYTES {
        preview.push('…');
    }
    Value { kind: "blob", text: preview }
}

/// Text cut to 192 bytes at a character boundary, and cut there too when it holds NUL; invalid UTF-8 becomes
/// U+FFFD (`boundedText`).
pub fn bounded_text(text: &[u8]) -> Value {
    if text.len() > PREVIEW_TEXT_BYTES || text.contains(&0) {
        let mut end = text.len().min(PREVIEW_TEXT_BYTES);
        // Cut before a character that straddles the limit instead of through it (at most UTFMax - 1 bytes back).
        let mut back = 0;
        while back < 3 && end < text.len() && end > 0 && !rune_start(text[end]) {
            end -= 1;
            back += 1;
        }
        let mut cut = to_valid_utf8(&text[..end]);
        cut.push('…');
        return Value { kind: "truncated", text: cut };
    }
    Value::text(to_valid_utf8(text))
}

fn rune_start(byte: u8) -> bool {
    byte & 0xC0 != 0x80
}

/// Go's `strings.ToValidUTF8(text, "\u{FFFD}")`: each run of invalid bytes becomes one replacement character.
fn to_valid_utf8(mut text: &[u8]) -> String {
    let mut out = String::with_capacity(text.len());
    let mut replaced = false;
    while !text.is_empty() {
        match std::str::from_utf8(text) {
            Ok(valid) => {
                out.push_str(valid);
                break;
            }
            Err(error) => {
                let valid = error.valid_up_to();
                if valid > 0 {
                    out.push_str(std::str::from_utf8(&text[..valid]).unwrap_or_default());
                    replaced = false;
                }
                let invalid = error.error_len().unwrap_or(text.len() - valid);
                if !replaced {
                    out.push('\u{FFFD}');
                    replaced = true;
                }
                text = &text[valid + invalid..];
            }
        }
    }
    out
}

/// A float as the Go driver prints it (`formatFloat`): the shortest digits that read back as the same value, in
/// plain notation for 1e-4 <= |v| < 1e15 and zero, else with an exponent of at least two digits.
pub fn format_float(number: f64) -> String {
    if number.is_nan() {
        return "NaN".into();
    }
    if number.is_infinite() {
        return if number > 0.0 { "Infinity" } else { "-Infinity" }.into();
    }
    let magnitude = number.abs();
    if magnitude == 0.0 || (1e-4..1e15).contains(&magnitude) {
        // Rust prints the shortest round-trip digits without an exponent, and "-0" for negative zero, as Go's 'f'.
        return format!("{number}");
    }
    let scientific = format!("{number:e}");
    let (mantissa, exponent) = scientific.split_once('e').unwrap_or((&scientific, "0"));
    let (sign, digits) = match exponent.strip_prefix('-') {
        Some(digits) => ('-', digits),
        None => ('+', exponent),
    };
    format!("{mantissa}e{sign}{digits:0>2}")
}

/// [`format_float`] for a 32-bit float (`formatFloat(float64(v), 32)`): the shortest digits that read back as the
/// same `f32`.
pub fn format_float32(number: f32) -> String {
    if number.is_nan() {
        return "NaN".into();
    }
    if number.is_infinite() {
        return if number > 0.0 { "Infinity" } else { "-Infinity" }.into();
    }
    let magnitude = f64::from(number).abs();
    if magnitude == 0.0 || (1e-4..1e15).contains(&magnitude) {
        return format!("{number}");
    }
    let scientific = format!("{number:e}");
    let (mantissa, exponent) = scientific.split_once('e').unwrap_or((&scientific, "0"));
    let (sign, digits) = match exponent.strip_prefix('-') {
        Some(digits) => ('-', digits),
        None => ('+', exponent),
    };
    format!("{mantissa}e{sign}{digits:0>2}")
}

/// Microseconds since 2000-01-01 00:00:00 UTC as Go's RFC3339Nano in a zone `offset` seconds east of UTC:
/// fractional seconds without trailing zeros, `Z` for UTC, else the offset in hours and minutes.
pub(crate) fn rfc3339(micros: i64, offset: i64) -> String {
    const UNIX_TO_2000: i64 = 946_684_800;
    let local = i128::from(micros) + i128::from(UNIX_TO_2000 + offset) * 1_000_000;
    let seconds = local.div_euclid(1_000_000);
    let fraction = local.rem_euclid(1_000_000);
    let days = seconds.div_euclid(86_400);
    let time = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let mut text = String::new();
    if year < 0 {
        text.push_str(&format!("-{:04}", -year));
    } else {
        text.push_str(&format!("{year:04}"));
    }
    text.push_str(&format!("-{month:02}-{day:02}T{:02}:{:02}:{:02}", time / 3600, time % 3600 / 60, time % 60));
    if fraction != 0 {
        let digits = format!("{fraction:06}");
        text.push('.');
        text.push_str(digits.trim_end_matches('0'));
    }
    if offset == 0 {
        text.push('Z');
    } else {
        // Go drops the seconds of an offset (local mean time), truncating towards zero.
        let minutes = offset.abs() / 60;
        text.push_str(&format!("{}{:02}:{:02}", if offset < 0 { '-' } else { '+' }, minutes / 60, minutes % 60));
    }
    text
}

/// The proleptic Gregorian date of a day count from 1970-01-01 (Howard Hinnant's algorithm).
pub(crate) fn civil_from_days(days: i128) -> (i128, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era = (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * shifted_month + 2) / 5 + 1) as u32;
    let month = if shifted_month < 10 { shifted_month + 3 } else { shifted_month - 9 } as u32;
    let year = year_of_era + era * 400 + i128::from(month <= 2);
    (year, month, day)
}

/// The offset of the driver's local zone, in seconds east of UTC, at an instant given in microseconds since
/// 2000-01-01 UTC. Go reads the same zone: the app starts the driver without `TZ`, so both use `/etc/localtime`.
pub(crate) fn local_offset(micros: i64) -> Result<i64, ()> {
    #[cfg(unix)]
    {
        let unix = micros.div_euclid(1_000_000) + 946_684_800;
        #[allow(clippy::useless_conversion)]
        let time: libc::time_t = unix.try_into().map_err(|_| ())?;
        // SAFETY: localtime_r writes only into the tm it is given.
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        if unsafe { libc::localtime_r(&time, &mut tm) }.is_null() {
            return Err(());
        }
        Ok(tm.tm_gmtoff)
    }
    #[cfg(windows)]
    {
        // The local time of the instant under the system's zone rules, minus the instant: Go's `time.Local` reads
        // the same zone from the system. Compiled, not run.
        use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};
        use windows::Win32::System::Time::{
            DYNAMIC_TIME_ZONE_INFORMATION, FileTimeToSystemTime, GetDynamicTimeZoneInformation, SystemTimeToFileTime, SystemTimeToTzSpecificLocalTimeEx,
        };
        // 100-nanosecond intervals since 1601-01-01 UTC.
        const EPOCH_2000: i64 = 125_911_584_000_000_000;
        let seconds = micros.div_euclid(1_000_000);
        let ticks = seconds.checked_mul(10_000_000).and_then(|ticks| ticks.checked_add(EPOCH_2000)).filter(|ticks| *ticks >= 0).ok_or(())?;
        let utc_file = FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 };
        let mut zone = DYNAMIC_TIME_ZONE_INFORMATION::default();
        let (mut utc, mut local, mut local_file) = (SYSTEMTIME::default(), SYSTEMTIME::default(), FILETIME::default());
        // SAFETY: every pointer names a local the call fills or reads.
        unsafe {
            if GetDynamicTimeZoneInformation(&mut zone) == u32::MAX {
                return Err(());
            }
            FileTimeToSystemTime(&utc_file, &mut utc).map_err(|_| ())?;
            SystemTimeToTzSpecificLocalTimeEx(Some(&zone), &utc, &mut local).map_err(|_| ())?;
            SystemTimeToFileTime(&local, &mut local_file).map_err(|_| ())?;
        }
        let local_ticks = (i64::from(local_file.dwHighDateTime) << 32) | i64::from(local_file.dwLowDateTime);
        Ok((local_ticks - ticks) / 10_000_000)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = micros;
        Err(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(oid: u32, raw: &[u8]) -> String {
        cell(oid, Some(raw)).unwrap().text
    }

    #[test]
    fn floats_print_as_in_go() {
        for (number, want) in [
            (0.1, "0.1"),
            (1e20, "1e+20"),
            (1e-5, "1e-05"),
            (123_456_789.125, "123456789.125"),
            (-0.0, "-0"),
            (1e15, "1e+15"),
            (999_999_999_999_999.0, "999999999999999"),
            (0.0001, "0.0001"),
            (1.5e-300, "1.5e-300"),
            (f64::NAN, "NaN"),
            (f64::NEG_INFINITY, "-Infinity"),
        ] {
            assert_eq!(format_float(number), want, "{number}");
        }
        // float4 is widened to float64 before printing, as in Go.
        assert_eq!(text(FLOAT4, &0.1f32.to_be_bytes()), "0.10000000149011612");
    }

    /// `TestFormatValuePrintsFloatsInPlainNotation` in `preview_values_test.go`. Its float32 cases call
    /// `formatValue` with a Go float32, which pgx never hands over: float4 arrives widened (see above).
    #[test]
    fn go_float_cases() {
        for (number, want) in [
            (1_234_567.5, "1234567.5"),
            (1e8, "100000000"),
            (0.1, "0.1"),
            (-0.00012, "-0.00012"),
            (0.0, "0"),
            (999_999_999_999_999.9, "999999999999999.9"),
            (1e15, "1e+15"),
            (0.00001, "1e-05"),
            (f64::NAN, "NaN"),
            (f64::INFINITY, "Infinity"),
            (f64::NEG_INFINITY, "-Infinity"),
        ] {
            assert_eq!(format_float(number), want, "{number}");
        }
    }

    /// `TestBoundedTextCutsOnACharacterBoundary` in `preview_values_test.go`.
    #[test]
    fn go_bounded_text_cases() {
        for (text, want) in [
            (format!("{}ğüş", "a".repeat(191)), "a".repeat(191)),
            (format!("{}茶茶", "a".repeat(190)), "a".repeat(190)),
            (format!("{}🐈x", "a".repeat(189)), "a".repeat(189)),
            (format!("{}ğrest", "a".repeat(190)), format!("{}ğ", "a".repeat(190))),
        ] {
            assert_eq!(bounded_text(text.as_bytes()), Value { kind: "truncated", text: format!("{want}…") });
        }
        assert_eq!(bounded_text(&[0x80; 200]), Value { kind: "truncated", text: "\u{FFFD}…".into() });
    }

    #[test]
    fn dates_print_as_in_go() {
        let days = |days: i32| text(DATE, &days.to_be_bytes());
        assert_eq!(days(8767), "2024-01-02T00:00:00Z");
        assert_eq!(days(i32::MAX), "infinity");
        let stamp = |micros: i64| text(TIMESTAMP, &micros.to_be_bytes());
        assert_eq!(stamp(757_479_845_123_456), "2024-01-02T03:04:05.123456Z");
        assert_eq!(stamp(757_479_845_500_000), "2024-01-02T03:04:05.5Z");
        assert_eq!(stamp(-1), "1999-12-31T23:59:59.999999Z");
        assert_eq!(rfc3339(0, 7016), "2000-01-01T01:56:56+01:56");
        assert_eq!(rfc3339(0, -16_200), "1999-12-31T19:30:00-04:30");
    }

    #[test]
    fn text_is_cut_as_in_go() {
        assert_eq!(bounded_text(b"abc"), Value::text("abc".into()));
        let long = "x".repeat(200);
        assert_eq!(bounded_text(long.as_bytes()).text, format!("{}…", "x".repeat(192)));
        assert_eq!(bounded_text(b"a\0b"), Value { kind: "truncated", text: "a\0b…".into() });
        // A two-byte character straddling the limit is left out whole.
        let straddle = format!("{}é", "x".repeat(191));
        assert_eq!(bounded_text(straddle.as_bytes()).text, format!("{}…", "x".repeat(191)));
        assert_eq!(bounded_text(b"a\xff\xfeb").text, "a\u{FFFD}b");
        assert_eq!(binary_preview(&[0xde, 0xad]), Value { kind: "blob", text: "dead".into() });
        assert_eq!(binary_preview(&[1; 65]).text, format!("{}…", "01".repeat(64)));
    }
}
