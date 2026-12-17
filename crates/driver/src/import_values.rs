//! Values written to a PostgreSQL or MySQL column by a reviewed write (`native_import_input.go`,
//! `transfer_jsonl_import.go`): which column types take them, the checks each value must pass, and what is sent for
//! it.

use crate::changes::Column;

/// A value as a reviewed write holds it, before it is bound to a column.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Raw {
    Null,
    Text(String),
    Bool(bool),
    Bytes(Vec<u8>),
    /// A JSON number, as written.
    Number(String),
}

/// A value as it is bound: PostgreSQL takes text or NULL, MySQL also Booleans and bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Bound {
    Null,
    Text(String),
    Bool(bool),
    Bytes(Vec<u8>),
}

impl Bound {
    /// The PostgreSQL parameter, which is always text.
    pub(crate) fn text(&self) -> Option<&str> {
        match self {
            Self::Text(text) => Some(text),
            _ => None,
        }
    }

    /// The MySQL argument, as go-sql-driver binds the Go value.
    pub(crate) fn typed(&self) -> crate::parameters::Typed {
        use crate::parameters::Typed;
        match self {
            Self::Null => Typed::Null,
            Self::Text(text) => Typed::Text(text.clone()),
            Self::Bool(value) => Typed::Boolean(*value),
            Self::Bytes(bytes) => Typed::Bytes(bytes.clone()),
        }
    }
}

/// `jsonlSQLType` for the engine: the column's type in upper case, without its modifier and, for MySQL, without
/// attributes such as `UNSIGNED`.
pub(crate) fn engine_base_type(field: &Column, mysql: bool) -> String {
    if !mysql {
        return base_type(field);
    }
    let name = field.Type.to_uppercase();
    let name = name.split('(').next().unwrap_or_default();
    name.split(' ').next().unwrap_or_default().trim().to_owned()
}

/// `jsonlSQLType` for PostgreSQL: the column's type without its modifier, in upper case.
pub(crate) fn base_type(field: &Column) -> String {
    if !field.ComparisonType.is_empty() {
        return field.ComparisonType.to_uppercase();
    }
    let name = field.Type.to_uppercase();
    name.split('(').next().unwrap_or_default().trim().to_owned()
}

fn binary_type(base: &str) -> bool {
    matches!(base, "BYTEA" | "BINARY" | "VARBINARY" | "BLOB" | "TINYBLOB" | "MEDIUMBLOB" | "LONGBLOB")
}

pub(crate) fn integer_bits(base: &str) -> u32 {
    match base {
        "TINYINT" => 8,
        "SMALLINT" => 16,
        "MEDIUMINT" => 24,
        "INTEGER" | "INT" => 32,
        "BIGINT" => 64,
        _ => 0,
    }
}

pub(crate) fn float_bits(base: &str) -> u32 {
    match base {
        "REAL" | "FLOAT" => 32,
        "DOUBLE" | "DOUBLE PRECISION" => 64,
        _ => 0,
    }
}

/// `nativeImportTypeSupported`.
pub(crate) fn type_supported(field: &Column) -> bool {
    engine_type_supported(field, false)
}

/// `nativeImportTypeSupported` for the engine.
pub(crate) fn engine_type_supported(field: &Column, mysql: bool) -> bool {
    let base = engine_base_type(field, mysql);
    binary_type(&base)
        || integer_bits(&base) != 0
        || float_bits(&base) != 0
        || matches!(
            base.as_str(),
            "NUMERIC"
                | "DECIMAL"
                | "BOOLEAN"
                | "TEXT"
                | "VARCHAR"
                | "CHAR"
                | "CHARACTER"
                | "CHARACTER VARYING"
                | "TINYTEXT"
                | "MEDIUMTEXT"
                | "LONGTEXT"
                | "JSON"
                | "JSONB"
                | "DATE"
                | "DATETIME"
                | "TIMESTAMP"
                | "TIMESTAMP WITH TIME ZONE"
                | "TIMESTAMP WITHOUT TIME ZONE"
                | "UUID"
        )
}

/// `nativeImportRequired`: a column an insert must name.
pub(crate) fn required(field: &Column) -> bool {
    !field.Generated && !field.Identity && field.Nullable.eq_ignore_ascii_case("no") && !field.Default.Valid
}

/// `jsonlTypeIntArgument`: the first type modifier, when it is a positive 32-bit number.
fn type_argument(declared: &str) -> Option<i64> {
    let (_, arguments) = declared.split_once('(')?;
    let value = arguments.split(')').next().unwrap_or_default();
    value.trim().parse::<i32>().ok().map(i64::from).filter(|number| *number > 0)
}

/// `validateNativeImportScalar` for PostgreSQL.
pub(crate) fn validate(field: &Column, item: &Raw) -> Result<(), ()> {
    engine_validate(field, item, false)
}

/// `validateNativeImportScalar` for the engine. MySQL also bounds bytes and text by the column's storage.
pub(crate) fn engine_validate(field: &Column, item: &Raw, mysql: bool) -> Result<(), ()> {
    let base = engine_base_type(field, mysql);
    let text = match item {
        Raw::Text(text) => text,
        Raw::Bytes(blob) if mysql => {
            let overflow = match base.as_str() {
                "TINYBLOB" => blob.len() > 255,
                "BLOB" => blob.len() > 65535,
                "MEDIUMBLOB" => blob.len() > (1 << 24) - 1,
                "VARBINARY" => type_argument(&field.Type).is_none_or(|limit| blob.len() as i64 > limit),
                _ => false,
            };
            return if overflow { Err(()) } else { Ok(()) };
        }
        _ => return Ok(()),
    };
    if text.contains('\0') {
        return Err(());
    }
    match base.as_str() {
        "VARCHAR" | "CHAR" | "CHARACTER" | "CHARACTER VARYING" => {
            if type_argument(&field.Type).is_some_and(|limit| text.chars().count() as i64 > limit) {
                return Err(());
            }
        }
        "TINYTEXT" | "TEXT" | "MEDIUMTEXT" if mysql => {
            let maximum = match base.as_str() {
                "TINYTEXT" => 255,
                "TEXT" => 65535,
                _ => (1 << 24) - 1,
            };
            if text.len() > maximum {
                return Err(());
            }
        }
        "JSON" | "JSONB" => {
            if !json_valid(text.as_bytes()) || !valid_surrogates(text.as_bytes()) {
                return Err(());
            }
        }
        "DATE" => {
            if !go_time::parses(go_time::DATE_ONLY, text) || text.starts_with("0000") {
                return Err(());
            }
        }
        "DATETIME" | "TIMESTAMP" | "TIMESTAMP WITH TIME ZONE" | "TIMESTAMP WITHOUT TIME ZONE" => {
            let layouts: &[&[go_time::Chunk]] =
                if base == "TIMESTAMP WITH TIME ZONE" { &[go_time::RFC3339_NANO, go_time::SPACED_ZONE] } else { &[go_time::DATE_TIME, go_time::T_DATE_TIME] };
            if !layouts.iter().any(|layout| go_time::parses(layout, text) && !text.starts_with("0000")) {
                return Err(());
            }
            // MySQL keeps no fraction unless the column declares one.
            let precision = type_argument(&field.Type).unwrap_or(if mysql { 0 } else { 6 });
            if let Some((_, fraction)) = text.split_once('.') {
                let digits = fraction.find(|char: char| !char.is_ascii_digit()).map_or(fraction, |end| &fraction[..end]);
                if digits.trim_end_matches('0').len() as i64 > precision {
                    return Err(());
                }
            }
        }
        "UUID" => {
            let bytes = text.as_bytes();
            if bytes.len() != 36 || bytes[8] != b'-' || bytes[13] != b'-' || bytes[18] != b'-' || bytes[23] != b'-' {
                return Err(());
            }
            if !bytes.iter().enumerate().all(|(index, byte)| matches!(index, 8 | 13 | 18 | 23) || byte.is_ascii_hexdigit()) {
                return Err(());
            }
        }
        _ => {}
    }
    Ok(())
}

/// `bindJSONLImportValue` for PostgreSQL: the text sent for the value, or `None` for NULL.
pub(crate) fn bind(field: &Column, item: &Raw) -> Result<Option<String>, ()> {
    let base = base_type(field);
    match item {
        Raw::Null => {
            if field.Nullable == "No" {
                return Err(());
            }
            Ok(None)
        }
        Raw::Text(value) => {
            if value.contains('\0')
                || integer_bits(&base) != 0
                || float_bits(&base) != 0
                || matches!(base.as_str(), "NUMERIC" | "DECIMAL" | "BOOLEAN")
                || binary_type(&base)
            {
                return Err(());
            }
            Ok(Some(value.clone()))
        }
        Raw::Bool(value) if base == "BOOLEAN" => Ok(Some(value.to_string())),
        Raw::Bool(_) => Err(()),
        Raw::Bytes(value) if base == "BYTEA" => Ok(Some(format!("\\x{}", hex(value)))),
        Raw::Bytes(_) => Err(()),
        Raw::Number(input) => bind_number(&base, &field.Type, input).map(Some),
    }
}

/// `bindJSONLImportValue` for MySQL.
pub(crate) fn bind_mysql(field: &Column, item: &Raw) -> Result<Bound, ()> {
    let base = engine_base_type(field, true);
    match item {
        Raw::Null => {
            if field.Nullable == "No" {
                return Err(());
            }
            Ok(Bound::Null)
        }
        Raw::Text(value) => {
            if integer_bits(&base) != 0 || float_bits(&base) != 0 || matches!(base.as_str(), "NUMERIC" | "DECIMAL" | "BOOLEAN") || binary_type(&base) {
                return Err(());
            }
            Ok(Bound::Text(value.clone()))
        }
        Raw::Bool(value) if matches!(base.as_str(), "TINYINT" | "BOOLEAN") => Ok(Bound::Bool(*value)),
        Raw::Bool(_) => Err(()),
        Raw::Bytes(value) if binary_type(&base) => {
            if base == "BINARY" && type_argument(&field.Type) != Some(value.len() as i64) {
                return Err(());
            }
            Ok(Bound::Bytes(value.clone()))
        }
        Raw::Bytes(_) => Err(()),
        Raw::Number(input) => bind_number(&base, &field.Type, input).map(Bound::Text),
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// `jsonlNumberShape`: the significant digits, the power of ten after them and the sign.
#[derive(Debug, PartialEq, Eq)]
struct Shape {
    digits: String,
    exponent: i64,
    negative: bool,
}

/// `jsonlDecimalShape`.
fn decimal_shape(input: &str) -> Result<Shape, ()> {
    if input.len() > 150_000 {
        return Err(());
    }
    let (mut input, negative) = match input.strip_prefix('-') {
        Some(rest) => (rest, true),
        None => (input, false),
    };
    let mut exponent = 0;
    if let Some(index) = input.find(['e', 'E']) {
        exponent = i64::from(input[index + 1..].parse::<i32>().map_err(|_| ())?);
        input = &input[..index];
    }
    let (whole, fraction) = input.split_once('.').unwrap_or((input, ""));
    let joined = format!("{whole}{fraction}");
    let digits = joined.trim_start_matches('0');
    if digits.is_empty() {
        return Ok(Shape { digits: "0".into(), exponent: 0, negative: false });
    }
    let significant = digits.trim_end_matches('0');
    exponent += digits.len() as i64 - significant.len() as i64 - fraction.len() as i64;
    Ok(Shape { digits: significant.to_owned(), exponent, negative })
}

impl Shape {
    /// `integerText`.
    fn integer_text(&self, bits: u32, unsigned: bool) -> Result<String, ()> {
        if self.exponent < 0 || self.digits.len() as i64 + self.exponent > 20 {
            return Err(());
        }
        let mut text = format!("{}{}", self.digits, "0".repeat(self.exponent as usize));
        if self.negative {
            text.insert(0, '-');
        }
        let number: i128 = text.parse().map_err(|_| ())?;
        let (lower, upper) = if unsigned { (0, 1i128 << bits) } else { (-(1i128 << (bits - 1)), 1i128 << (bits - 1)) };
        // `strconv.ParseUint` refuses any sign, even on zero.
        if number < lower || number >= upper || unsigned && self.negative {
            return Err(());
        }
        Ok(text)
    }

    /// `floatValue`: the number must be exactly a value of the float type, as Go formats it at either width.
    fn float_fits(&self, input: &str, bits: u32) -> bool {
        // `ParseFloat(input, 32)` rounds once, to the nearest float32.
        let value = if bits == 32 { input.parse::<f32>().map(f64::from) } else { input.parse::<f64>() };
        let Ok(value) = value else { return false };
        if !value.is_finite() {
            return false;
        }
        let renderings = [if bits == 32 { format!("{:e}", value as f32) } else { format!("{value:e}") }, format!("{value:e}")];
        renderings.iter().any(|rendered| decimal_shape(rendered).is_ok_and(|shape| shape == *self))
    }
}

/// `bindJSONLImportNumber` for PostgreSQL.
fn bind_number(base: &str, declared: &str, input: &str) -> Result<String, ()> {
    let shape = decimal_shape(input)?;
    let bits = integer_bits(base);
    if bits != 0 {
        return shape.integer_text(bits, declared.to_uppercase().contains("UNSIGNED"));
    }
    let bits = float_bits(base);
    if bits != 0 {
        return if shape.float_fits(input, bits) { Ok(input.to_owned()) } else { Err(()) };
    }
    if base == "DECIMAL" || base == "NUMERIC" {
        if shape.negative && declared.to_uppercase().contains("UNSIGNED") {
            return Err(());
        }
        check_decimal_scale(declared, &shape)?;
        return Ok(input.to_owned());
    }
    Err(())
}

/// `jsonlCheckDecimalScale`.
fn check_decimal_scale(declared: &str, shape: &Shape) -> Result<(), ()> {
    if shape.digits == "0" {
        return Ok(());
    }
    let Some((_, arguments)) = declared.split_once('(') else { return Ok(()) };
    let arguments = arguments.split(')').next().unwrap_or_default();
    let (precision, scale) = match arguments.split_once(',') {
        Some((precision, scale)) => (precision.trim().parse::<i32>().map_err(|_| ())?, scale.trim().parse::<i32>().map_err(|_| ())?),
        None => (arguments.trim().parse::<i32>().map_err(|_| ())?, 0),
    };
    let (precision, scale) = (i64::from(precision), i64::from(scale));
    if precision <= 0 || shape.exponent < -scale || shape.exponent + shape.digits.len() as i64 > precision - scale {
        return Err(());
    }
    Ok(())
}

/// `validJSONLSurrogates`: every `\u` escape of a surrogate is a high one followed by a low one.
pub(crate) fn valid_surrogates(mut line: &[u8]) -> bool {
    let code = |digits: &[u8]| std::str::from_utf8(digits).ok().and_then(|digits| u16::from_str_radix(digits, 16).ok());
    loop {
        let Some(index) = line.iter().position(|&byte| byte == b'\\') else { return true };
        if index + 1 == line.len() {
            return true;
        }
        line = &line[index + 1..];
        if line.len() < 5 || line[0] != b'u' {
            line = &line[1..];
            continue;
        }
        let high = code(&line[1..5]);
        line = &line[5..];
        let Some(high) = high.filter(|code| (0xd800..=0xdfff).contains(code)) else { continue };
        if high >= 0xdc00 || !line.starts_with(b"\\u") || line.len() < 6 {
            return false;
        }
        if !code(&line[2..6]).is_some_and(|low| (0xdc00..=0xdfff).contains(&low)) {
            return false;
        }
        line = &line[6..];
    }
}

/// `json.Valid`: one JSON value with optional surrounding white space, nested at most 10,000 deep.
pub(crate) fn json_valid(input: &[u8]) -> bool {
    const MAX_DEPTH: usize = 10_000;
    let mut index = 0;
    let space = |index: &mut usize| {
        while input.get(*index).is_some_and(|byte| matches!(byte, b' ' | b'\t' | b'\r' | b'\n')) {
            *index += 1;
        }
    };
    // Each open container: `true` for an object.
    let mut stack: Vec<bool> = Vec::new();
    space(&mut index);
    'value: loop {
        match input.get(index) {
            Some(b'{') => {
                stack.push(true);
                if stack.len() > MAX_DEPTH {
                    return false;
                }
                index += 1;
                space(&mut index);
                if input.get(index) == Some(&b'}') {
                    index += 1;
                    stack.pop();
                } else {
                    if !string(input, &mut index) {
                        return false;
                    }
                    space(&mut index);
                    if input.get(index) != Some(&b':') {
                        return false;
                    }
                    index += 1;
                    space(&mut index);
                    continue 'value;
                }
            }
            Some(b'[') => {
                stack.push(false);
                if stack.len() > MAX_DEPTH {
                    return false;
                }
                index += 1;
                space(&mut index);
                if input.get(index) == Some(&b']') {
                    index += 1;
                    stack.pop();
                } else {
                    continue 'value;
                }
            }
            Some(b'"') => {
                if !string(input, &mut index) {
                    return false;
                }
            }
            Some(b't') if input[index..].starts_with(b"true") => index += 4,
            Some(b'f') if input[index..].starts_with(b"false") => index += 5,
            Some(b'n') if input[index..].starts_with(b"null") => index += 4,
            Some(b'-' | b'0'..=b'9') => {
                if !number(input, &mut index) {
                    return false;
                }
            }
            _ => return false,
        }
        // After a value: close containers or move to the next element.
        loop {
            space(&mut index);
            let Some(&object) = stack.last() else {
                return index == input.len();
            };
            match input.get(index) {
                Some(b',') => {
                    index += 1;
                    space(&mut index);
                    if object {
                        if !string(input, &mut index) {
                            return false;
                        }
                        space(&mut index);
                        if input.get(index) != Some(&b':') {
                            return false;
                        }
                        index += 1;
                        space(&mut index);
                    }
                    continue 'value;
                }
                Some(b'}') if object => {
                    index += 1;
                    stack.pop();
                }
                Some(b']') if !object => {
                    index += 1;
                    stack.pop();
                }
                _ => return false,
            }
        }
    }
}

/// A JSON string at `index`, which moves past it.
fn string(input: &[u8], index: &mut usize) -> bool {
    if input.get(*index) != Some(&b'"') {
        return false;
    }
    *index += 1;
    loop {
        match input.get(*index) {
            None => return false,
            Some(b'"') => {
                *index += 1;
                return true;
            }
            Some(b'\\') => match input.get(*index + 1) {
                Some(b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't') => *index += 2,
                Some(b'u') => {
                    if !input.get(*index + 2..*index + 6).is_some_and(|digits| digits.iter().all(u8::is_ascii_hexdigit)) {
                        return false;
                    }
                    *index += 6;
                }
                _ => return false,
            },
            Some(&byte) if byte < 0x20 => return false,
            Some(_) => *index += 1,
        }
    }
}

/// A JSON number at `index`, which moves past it.
fn number(input: &[u8], index: &mut usize) -> bool {
    let digits = |index: &mut usize| {
        let start = *index;
        while input.get(*index).is_some_and(u8::is_ascii_digit) {
            *index += 1;
        }
        *index > start
    };
    if input.get(*index) == Some(&b'-') {
        *index += 1;
    }
    match input.get(*index) {
        Some(b'0') => *index += 1,
        Some(b'1'..=b'9') => {
            digits(index);
        }
        _ => return false,
    }
    if input.get(*index) == Some(&b'.') {
        *index += 1;
        if !digits(index) {
            return false;
        }
    }
    if matches!(input.get(*index), Some(b'e' | b'E')) {
        *index += 1;
        if matches!(input.get(*index), Some(b'+' | b'-')) {
            *index += 1;
        }
        if !digits(index) {
            return false;
        }
    }
    true
}

/// Go's `time.Parse` for the layouts reviewed writes accept.
pub(crate) mod go_time {
    /// A layout element.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Chunk {
        Literal(&'static str),
        Year,
        Month,
        Day,
        Hour,
        Minute,
        Second,
        /// `.999999999`: an optional fraction.
        Fraction,
        /// `Z07:00`.
        Zone,
    }
    use Chunk::*;

    /// `time.DateOnly`.
    pub const DATE_ONLY: &[Chunk] = &[Year, Literal("-"), Month, Literal("-"), Day];
    /// `time.DateTime`.
    pub const DATE_TIME: &[Chunk] = &[Year, Literal("-"), Month, Literal("-"), Day, Literal(" "), Hour, Literal(":"), Minute, Literal(":"), Second];
    /// `2006-01-02T15:04:05`.
    pub const T_DATE_TIME: &[Chunk] = &[Year, Literal("-"), Month, Literal("-"), Day, Literal("T"), Hour, Literal(":"), Minute, Literal(":"), Second];
    /// `time.RFC3339Nano`.
    pub const RFC3339_NANO: &[Chunk] =
        &[Year, Literal("-"), Month, Literal("-"), Day, Literal("T"), Hour, Literal(":"), Minute, Literal(":"), Second, Fraction, Zone];
    /// `2006-01-02 15:04:05Z07:00`.
    pub const SPACED_ZONE: &[Chunk] = &[Year, Literal("-"), Month, Literal("-"), Day, Literal(" "), Hour, Literal(":"), Minute, Literal(":"), Second, Zone];

    fn digit(value: &[u8], index: usize) -> bool {
        value.get(index).is_some_and(u8::is_ascii_digit)
    }

    /// `getnum`: one or two digits, or exactly two when `fixed`.
    fn number(value: &mut &[u8], fixed: bool) -> Option<u32> {
        if !digit(value, 0) {
            return None;
        }
        if !digit(value, 1) {
            if fixed {
                return None;
            }
            let number = u32::from(value[0] - b'0');
            *value = &value[1..];
            return Some(number);
        }
        let number = u32::from(value[0] - b'0') * 10 + u32::from(value[1] - b'0');
        *value = &value[2..];
        Some(number)
    }

    /// `skip`: a space in the layout matches one or more spaces.
    fn skip(value: &mut &[u8], literal: &str) -> bool {
        let mut prefix = literal.as_bytes();
        while let Some(&first) = prefix.first() {
            if first == b' ' {
                if value.first().is_some_and(|byte| *byte != b' ') {
                    return false;
                }
                while prefix.first() == Some(&b' ') {
                    prefix = &prefix[1..];
                }
                while value.first() == Some(&b' ') {
                    *value = &value[1..];
                }
                continue;
            }
            if value.first() != Some(&first) {
                return false;
            }
            prefix = &prefix[1..];
            *value = &value[1..];
        }
        true
    }

    fn comma_or_period(byte: u8) -> bool {
        byte == b'.' || byte == b','
    }

    fn leap(year: u32) -> bool {
        year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400))
    }

    /// Whether `time.Parse(layout, text)` succeeds.
    pub fn parses(layout: &[Chunk], text: &str) -> bool {
        let mut value = text.as_bytes();
        let (mut year, mut month, mut day) = (0, 1, 1);
        for (position, chunk) in layout.iter().enumerate() {
            match *chunk {
                Literal(literal) => {
                    if !skip(&mut value, literal) {
                        return false;
                    }
                }
                Year => {
                    if value.len() < 4 || !value[..4].iter().all(u8::is_ascii_digit) {
                        return false;
                    }
                    year = value[..4].iter().fold(0, |sum, byte| sum * 10 + u32::from(byte - b'0'));
                    value = &value[4..];
                }
                Month => match number(&mut value, true) {
                    Some(number @ 1..=12) => month = number,
                    _ => return false,
                },
                Day => match number(&mut value, true) {
                    Some(number) => day = number,
                    None => return false,
                },
                Hour => {
                    if !number(&mut value, false).is_some_and(|hour| hour < 24) {
                        return false;
                    }
                }
                Minute => {
                    if !number(&mut value, true).is_some_and(|minute| minute < 60) {
                        return false;
                    }
                }
                Second => {
                    if !number(&mut value, true).is_some_and(|second| second < 60) {
                        return false;
                    }
                    // A fraction the layout does not name is still read.
                    if value.len() >= 2 && comma_or_period(value[0]) && digit(value, 1) && layout.get(position + 1) != Some(&Fraction) {
                        let mut end = 2;
                        while digit(value, end) {
                            end += 1;
                        }
                        value = &value[end..];
                    }
                }
                Fraction => {
                    if value.len() >= 2 && comma_or_period(value[0]) && value[1].is_ascii_digit() {
                        let mut end = 1;
                        while digit(value, end) {
                            end += 1;
                        }
                        value = &value[end..];
                    }
                }
                Zone => {
                    if value.first() == Some(&b'Z') {
                        value = &value[1..];
                        continue;
                    }
                    if value.len() < 6 || value[3] != b':' {
                        return false;
                    }
                    let (sign, mut hours, mut minutes) = (value[0], &value[1..3], &value[4..6]);
                    value = &value[6..];
                    let (Some(hour), Some(minute)) = (number(&mut hours, true), number(&mut minutes, true)) else { return false };
                    if hour > 24 || minute > 60 || !matches!(sign, b'+' | b'-') {
                        return false;
                    }
                }
            }
        }
        if !value.is_empty() {
            return false;
        }
        let days = match month {
            2 if leap(year) => 29,
            2 => 28,
            4 | 6 | 9 | 11 => 30,
            _ => 31,
        };
        (1..=days).contains(&day)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_parse_as_in_go() {
        use go_time::*;
        let date = |text| parses(DATE_ONLY, text);
        assert!(date("2024-02-29") && !date("2023-02-29") && !date("2024-2-01") && !date("2024-13-01") && !date("2024-01-00"));
        assert!(date("0000-01-01") && !date("+024-01-01") && !date("2024-01-01 ") && !date("2024-01-01x"));
        let plain = |text| parses(DATE_TIME, text);
        assert!(plain("2024-01-02 3:04:05") && plain("2024-01-02   03:04:05") && plain("2024-01-02 03:04:05.123") && plain("2024-01-02 03:04:05,1"));
        assert!(!plain("2024-01-02 24:00:00") && !plain("2024-01-02 03:4:05") && !plain("2024-01-02 03:04:60") && !plain("2024-01-02 03:04:05."));
        let zoned = |text| parses(RFC3339_NANO, text);
        assert!(zoned("2024-01-02T03:04:05Z") && zoned("2024-01-02T03:04:05.5+03:00") && zoned("2024-01-02T03:04:05,5-24:00"));
        assert!(!zoned("2024-01-02T03:04:05") && !zoned("2024-01-02T03:04:05+0300") && !zoned("2024-01-02T03:04:05+25:00") && !zoned("2024-01-02T03:04:05z"));
        assert!(parses(SPACED_ZONE, "2024-01-02 03:04:05.25Z") && !parses(SPACED_ZONE, "2024-01-02T03:04:05Z"));
        assert!(plain("2024-01-02  3:04:05") && parses(T_DATE_TIME, "2024-01-02T3:04:05.5"));
        assert!(!zoned("2024-01-02T03:04:05.Z") && zoned("2024-01-02T03:04:05+03:60") && !zoned("2024-01-02T03:04:05+03:61"));
    }

    #[test]
    fn json_validates_as_in_go() {
        for valid in ["{}", " [1, -0.5e+3, \"a\\u00e9\", true, null, {\"k\": []}] ", "\"\\/\"", "0"] {
            assert!(json_valid(valid.as_bytes()), "{valid}");
        }
        for invalid in ["", "01", "1.", "[1,]", "{\"a\"}", "{,}", "\"\t\"", "[1] [2]", "tru", "-", "\"\\x\"", "{\"a\":1,}"] {
            assert!(!json_valid(invalid.as_bytes()), "{invalid}");
        }
        assert!(json_valid(format!("{}{}", "[".repeat(10_000), "]".repeat(10_000)).as_bytes()));
        assert!(!json_valid(format!("{}{}", "[".repeat(10_001), "]".repeat(10_001)).as_bytes()));
    }

    #[test]
    fn numbers_bind_as_in_go() {
        assert_eq!(bind_number("INTEGER", "integer", "1.0e1"), Ok("10".into()));
        assert_eq!(bind_number("SMALLINT", "smallint", "32768"), Err(()));
        assert_eq!(bind_number("SMALLINT", "smallint", "-32768"), Ok("-32768".into()));
        assert_eq!(bind_number("INTEGER", "integer", "1.5"), Err(()));
        assert_eq!(bind_number("REAL", "real", "0.1"), Ok("0.1".into()));
        assert_eq!(bind_number("REAL", "real", "0.1000000001"), Err(()));
        assert_eq!(bind_number("DOUBLE PRECISION", "double precision", "1e308"), Ok("1e308".into()));
        assert_eq!(bind_number("NUMERIC", "numeric(6,2)", "1234.56"), Ok("1234.56".into()));
        assert_eq!(bind_number("NUMERIC", "numeric(6,2)", "12345.6"), Err(()));
        assert_eq!(bind_number("NUMERIC", "numeric(6,2)", "1.005"), Err(()));
        assert_eq!(bind_number("NUMERIC", "numeric", "1e-400"), Ok("1e-400".into()));
        assert_eq!(bind_number("TEXT", "text", "1"), Err(()));
    }
}
