//! The SQL Server editor's SELECT (`sqlserver_select*.go`, `sqlserver_explain*.go`): a deliberately small grammar
//! parsed into typed syntax, rebuilt as a statement with bound values, run as a preview or explained with SHOWPLAN.

use std::collections::{BTreeMap, HashMap};

use crate::sqlserver::{ColumnInfo, quote, valid_identifier};

const INPUT_BYTES: usize = 32 * 1024;
const TEXT_BYTES: usize = 4096;
const MAX_TOP: i64 = 100_000;
const MAX_PAGE: i64 = 100_000;
const LIKE_MAX_CODE_UNITS: usize = 4_000;
const WHERE_MAX_DEPTH: usize = 8;
const LIST_LIMIT: usize = 16;
const COUNT_LIMIT: usize = 16;
const GROUP_LIMIT: usize = 3;
const FILTER_LIMIT: usize = 5;
const SORT_LIMIT: usize = 5;
const COLUMN_LIMIT: usize = 32;
const QUERY_LIMIT: i64 = 200;
const DECIMAL_MAX_PRECISION: i64 = 38;
const EXPORT_SENTINEL: &str = "__dataflect_export_oversized";

/// `errSQLServerUnsupportedSelect`, which the app reads as a syntax error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Unsupported;

/// An operand as the parser types it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Operand {
    Int(i64),
    Text(String),
    Decimal(String),
    Float(f64),
    Bool(bool),
    /// A SQL NULL operand (`sqlServerSelectBoundNull`).
    Null,
    Parameter(String),
}

#[derive(Debug, Clone, PartialEq)]
enum FilterValue {
    Scalar(Operand),
    List(Vec<Operand>),
    Range([Operand; 2]),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Operator {
    Equal,
    NotEqual,
    Less,
    LessEqual,
    Greater,
    GreaterEqual,
    Like,
    NotLike,
    In,
    NotIn,
    Between,
    NotBetween,
    IsNull,
    IsNotNull,
}

impl Operator {
    fn sql(self) -> &'static str {
        match self {
            Self::Equal => "=",
            Self::NotEqual => "<>",
            Self::Less => "<",
            Self::LessEqual => "<=",
            Self::Greater => ">",
            Self::GreaterEqual => ">=",
            Self::Like => "LIKE",
            Self::NotLike => "NOT LIKE",
            Self::In => "IN",
            Self::NotIn => "NOT IN",
            Self::Between => "BETWEEN",
            Self::NotBetween => "NOT BETWEEN",
            Self::IsNull => "IS NULL",
            Self::IsNotNull => "IS NOT NULL",
        }
    }

    /// `acceptsValue`.
    fn accepts(self, value: &Operand) -> bool {
        match self {
            Self::Equal | Self::NotEqual | Self::In | Self::NotIn => true,
            Self::Between | Self::NotBetween if *value == Operand::Null => true,
            Self::Between | Self::NotBetween | Self::Less | Self::LessEqual | Self::Greater | Self::GreaterEqual => match value {
                Operand::Int(_) | Operand::Decimal(_) => true,
                Operand::Text(text) => decimal_shape(text).is_some() || temporal_type(text) != 0,
                _ => false,
            },
            Self::Like | Self::NotLike => match value {
                Operand::Null => true,
                Operand::Text(pattern) => valid_like_pattern(pattern),
                _ => false,
            },
            Self::IsNull | Self::IsNotNull => false,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
struct Filter {
    column: String,
    operator: Operator,
    /// `None` for IS NULL and IS NOT NULL.
    value: Option<FilterValue>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WhereToken {
    Predicate,
    And,
    Or,
    Open,
    Close,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CountKind {
    Rows,
    RowsBig,
}

impl CountKind {
    fn sql(self) -> &'static str {
        match self {
            Self::Rows => "COUNT",
            Self::RowsBig => "COUNT_BIG",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
struct Count {
    kind: CountKind,
    /// Empty for `COUNT(*)`.
    column: String,
    name: String,
    distinct: bool,
}

#[derive(Debug, Clone, PartialEq)]
struct Page {
    offset: Operand,
    fetch: Option<Operand>,
}

/// A parsed SELECT (`sqlServerSelect`).
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Select {
    pub(crate) schema: String,
    pub(crate) name: String,
    top: Option<i64>,
    star: bool,
    columns: Vec<String>,
    counts: Vec<Count>,
    filters: Vec<Filter>,
    /// Empty for a conjunction without grouping.
    tokens: Vec<WhereToken>,
    sorts: Vec<(String, bool)>,
    page: Option<Page>,
}

// ---------------------------------------------------------------------------------------------------------------
// Parsing (`parseSQLServerSelect`).

fn identifier_start(byte: u8) -> bool {
    byte == b'_' || byte.is_ascii_alphabetic()
}

fn identifier_part(byte: u8) -> bool {
    identifier_start(byte) || byte.is_ascii_digit()
}

/// `sqlServerEditDecimalShape`: the integer digits (0 for a lone zero) and fraction digits of a plain decimal.
pub(crate) fn decimal_shape(value: &str) -> Option<(i64, i64)> {
    if value.len() > DECIMAL_MAX_PRECISION as usize + 3 {
        return None;
    }
    let (magnitude, negative) = match value.strip_prefix('-') {
        Some(rest) => (rest, true),
        None => (value, false),
    };
    let (integer, fraction, dot) = match magnitude.split_once('.') {
        Some((integer, fraction)) => (integer, fraction, true),
        None => (magnitude, "", false),
    };
    if integer.is_empty() || integer.len() > 1 && integer.starts_with('0') || dot && fraction.is_empty() {
        return None;
    }
    let mut nonzero = false;
    for part in [integer, fraction] {
        for digit in part.bytes() {
            if !digit.is_ascii_digit() {
                return None;
            }
            nonzero |= digit != b'0';
        }
    }
    let whole = if integer == "0" { 0 } else { integer.len() as i64 };
    let fraction = fraction.len() as i64;
    (whole + fraction <= DECIMAL_MAX_PRECISION && (!negative || nonzero)).then_some((whole, fraction))
}

/// `sqlServerTemporalLiteralType`: 40 for a `2006-01-02` date, 42 for a `2006-01-02T15:04:05` time with up to seven
/// fraction digits, else 0.
fn temporal_type(value: &str) -> i64 {
    let bytes = value.as_bytes();
    let (length, type_id) = if bytes.len() == 10 {
        (10, 40)
    } else {
        if bytes.len() != 19 && (bytes.len() < 21 || bytes.len() > 27 || bytes[19] != b'.' || !bytes[20..].iter().all(u8::is_ascii_digit)) {
            return 0;
        }
        (19, 42)
    };
    let number = |range: std::ops::Range<usize>| -> Option<u32> {
        let digits = &bytes[range];
        digits.iter().all(u8::is_ascii_digit).then(|| digits.iter().fold(0, |value, digit| value * 10 + u32::from(digit - b'0')))
    };
    let separators: &[(usize, u8)] = &[(4, b'-'), (7, b'-'), (10, b'T'), (13, b':'), (16, b':')];
    if separators.iter().filter(|(index, _)| *index < length).any(|(index, separator)| bytes[*index] != *separator) {
        return 0;
    }
    let (Some(year), Some(month), Some(day)) = (number(0..4), number(5..7), number(8..10)) else { return 0 };
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return 0,
    };
    if year == 0 || day == 0 || day > days {
        return 0;
    }
    if length == 19 {
        let (Some(hour), Some(minute), Some(second)) = (number(11..13), number(14..16), number(17..19)) else { return 0 };
        if hour > 23 || minute > 59 || second > 59 {
            return 0;
        }
    }
    type_id
}

/// `validSQLServerLikePattern`: within SQL Server's 8,000-byte pattern as UTF-16.
fn valid_like_pattern(pattern: &str) -> bool {
    pattern.len() <= TEXT_BYTES && !pattern.contains('\0') && pattern.encode_utf16().count() <= LIKE_MAX_CODE_UNITS
}

/// `strings.EqualFold`: equal under Unicode simple case folding.
pub(crate) fn equal_fold(left: &str, right: &str) -> bool {
    let fold = |char: char| -> (char, char) {
        let mut lower = char.to_lowercase();
        let mut upper = char.to_uppercase();
        let single = |iter: &mut dyn Iterator<Item = char>| match (iter.next(), iter.next()) {
            (Some(one), None) => one,
            _ => char,
        };
        // The dotless and dotted I fold only to themselves.
        if matches!(char, 'ı' | 'İ') {
            return (char, char);
        }
        (single(&mut lower), single(&mut upper))
    };
    let mut right_chars = right.chars();
    for one in left.chars() {
        let Some(other) = right_chars.next() else { return false };
        if one == other {
            continue;
        }
        let (one_lower, one_upper) = fold(one);
        let (other_lower, other_upper) = fold(other);
        if one_lower != other_lower && one_upper != other_upper {
            return false;
        }
    }
    right_chars.next().is_none()
}

fn valid_count_name(name: &str, keys: &[String], counts: &[Count]) -> bool {
    valid_identifier(name)
        && !equal_fold(name, EXPORT_SENTINEL)
        && !keys.iter().any(|key| equal_fold(key, name))
        && !counts.iter().any(|count| equal_fold(&count.name, name))
}

fn valid_group_keys(keys: &[String]) -> bool {
    !keys.is_empty() && keys.len() <= GROUP_LIMIT && keys.iter().enumerate().all(|(index, key)| valid_count_name(key, &keys[..index], &[]))
}

struct Parser<'a> {
    rest: &'a str,
    qualifier: String,
}

impl<'a> Parser<'a> {
    fn space(&mut self) {
        self.rest = self.rest.trim_start_matches([' ', '\t', '\r', '\n']);
    }

    fn keyword(&mut self, keyword: &str) -> bool {
        self.space();
        let bytes = self.rest.as_bytes();
        let end = keyword.len();
        if bytes.len() < end || !bytes[..end].eq_ignore_ascii_case(keyword.as_bytes()) || bytes.len() > end && identifier_part(bytes[end]) {
            return false;
        }
        self.rest = &self.rest[end..];
        true
    }

    fn symbol(&mut self, symbol: u8) -> bool {
        self.space();
        if self.rest.as_bytes().first() != Some(&symbol) {
            return false;
        }
        self.rest = &self.rest[1..];
        true
    }

    fn count_start(&mut self) -> Option<CountKind> {
        let before = self.rest;
        let kind = if self.keyword("COUNT") {
            Some(CountKind::Rows)
        } else if self.keyword("COUNT_BIG") {
            Some(CountKind::RowsBig)
        } else {
            None
        };
        if kind.is_some() && self.symbol(b'(') {
            return kind;
        }
        self.rest = before;
        None
    }

    fn count_projection(&mut self, first: CountKind, keys: &[String]) -> Option<Vec<Count>> {
        let mut counts: Vec<Count> = Vec::new();
        let mut kind = Some(first);
        while let Some(current) = kind {
            if counts.len() >= COUNT_LIMIT {
                break;
            }
            let mut count = Count { kind: current, column: String::new(), name: current.sql().to_lowercase(), distinct: false };
            count.distinct = self.keyword("DISTINCT");
            if count.distinct || !self.symbol(b'*') {
                count.column = self.column(false).0;
                if count.column.is_empty() {
                    return None;
                }
            }
            if !self.symbol(b')') {
                return None;
            }
            if self.keyword("AS") {
                count.name = self.identifier();
            }
            if !valid_count_name(&count.name, keys, &counts) {
                return None;
            }
            counts.push(count);
            if !self.symbol(b',') {
                return Some(counts);
            }
            kind = self.count_start();
        }
        None
    }

    fn group_keys(&mut self, selected: &[String]) -> bool {
        let mut seen: Vec<String> = Vec::new();
        for _ in selected {
            let name = self.column(false).0;
            if !selected.contains(&name) || seen.contains(&name) {
                return false;
            }
            seen.push(name);
            if !self.symbol(b',') {
                return seen.len() == selected.len();
            }
        }
        false
    }

    /// A column, perhaps qualified by the one alias every qualifier must name; `(name, star)`.
    fn column(&mut self, allow_star: bool) -> (String, bool) {
        let name = self.identifier();
        if name.is_empty() || !self.symbol(b'.') {
            return (name, false);
        }
        if !self.qualifier.is_empty() && self.qualifier != name {
            return (String::new(), false);
        }
        self.qualifier = name;
        if allow_star && self.symbol(b'*') {
            return (String::new(), true);
        }
        (self.identifier(), false)
    }

    fn top(&mut self) -> Option<i64> {
        let parenthesized = self.symbol(b'(');
        let value = self.row_count_literal(MAX_TOP)?;
        if parenthesized && !self.symbol(b')') {
            return None;
        }
        Some(value)
    }

    fn row_count_literal(&mut self, maximum: i64) -> Option<i64> {
        self.space();
        let bytes = self.rest.as_bytes();
        let end = bytes.iter().take_while(|byte| byte.is_ascii_digit()).count();
        if end == 0 || end > 6 || end < bytes.len() && identifier_part(bytes[end]) {
            return None;
        }
        let value: i64 = self.rest[..end].parse().ok()?;
        if value > maximum {
            return None;
        }
        self.rest = &self.rest[end..];
        Some(value)
    }

    fn pagination(&mut self) -> Option<Page> {
        let offset = self.page_value(0)?;
        if !self.row_keyword() {
            return None;
        }
        let mut page = Page { offset, fetch: None };
        if self.keyword("FETCH") {
            if !self.keyword("NEXT") && !self.keyword("FIRST") {
                return None;
            }
            page.fetch = Some(self.page_value(1)?);
            if !self.row_keyword() || !self.keyword("ONLY") {
                return None;
            }
        }
        Some(page)
    }

    fn row_keyword(&mut self) -> bool {
        self.keyword("ROW") || self.keyword("ROWS")
    }

    fn page_value(&mut self, minimum: i64) -> Option<Operand> {
        self.space();
        if self.rest.starts_with("{{") {
            return self.parameter();
        }
        let value = self.row_count_literal(MAX_PAGE)?;
        (value >= minimum).then_some(Operand::Int(value))
    }

    fn where_clause(&mut self, plan: &mut Select, depth: usize) -> bool {
        loop {
            if self.symbol(b'(') {
                if depth == WHERE_MAX_DEPTH {
                    return false;
                }
                plan.tokens.push(WhereToken::Open);
                if !self.where_clause(plan, depth + 1) || !self.symbol(b')') {
                    return false;
                }
                plan.tokens.push(WhereToken::Close);
            } else {
                if plan.filters.len() == FILTER_LIMIT {
                    return false;
                }
                let Some(filter) = self.filter() else { return false };
                plan.filters.push(filter);
                plan.tokens.push(WhereToken::Predicate);
            }
            if self.keyword("AND") {
                plan.tokens.push(WhereToken::And);
            } else if self.keyword("OR") {
                plan.tokens.push(WhereToken::Or);
            } else {
                return true;
            }
        }
    }

    fn filter(&mut self) -> Option<Filter> {
        let column = self.column(false).0;
        if column.is_empty() {
            return None;
        }
        let operator = self.operator()?;
        let value = match operator {
            Operator::Equal
            | Operator::NotEqual
            | Operator::Less
            | Operator::LessEqual
            | Operator::Greater
            | Operator::GreaterEqual
            | Operator::Like
            | Operator::NotLike => {
                let value = self.operand()?;
                if !matches!(value, Operand::Parameter(_)) && !operator.accepts(&value) {
                    return None;
                }
                Some(FilterValue::Scalar(value))
            }
            Operator::In | Operator::NotIn => Some(FilterValue::List(self.membership_list()?)),
            Operator::Between | Operator::NotBetween => Some(FilterValue::Range(self.range_bounds(operator)?)),
            Operator::IsNull | Operator::IsNotNull => None,
        };
        Some(Filter { column, operator, value })
    }

    fn membership_list(&mut self) -> Option<Vec<Operand>> {
        if !self.symbol(b'(') {
            return None;
        }
        let mut list = Vec::new();
        while list.len() < LIST_LIMIT {
            list.push(self.nullable_operand()?);
            if self.symbol(b')') {
                return Some(list);
            }
            if !self.symbol(b',') {
                break;
            }
        }
        None
    }

    fn range_bounds(&mut self, operator: Operator) -> Option<[Operand; 2]> {
        let mut bounds = [Operand::Null, Operand::Null];
        for (index, bound) in bounds.iter_mut().enumerate() {
            if index != 0 && !self.keyword("AND") {
                return None;
            }
            let value = self.nullable_operand()?;
            if !matches!(value, Operand::Parameter(_)) && !operator.accepts(&value) {
                return None;
            }
            *bound = value;
        }
        Some(bounds)
    }

    fn nullable_operand(&mut self) -> Option<Operand> {
        if self.keyword("NULL") {
            return Some(Operand::Null);
        }
        self.operand()
    }

    fn operator(&mut self) -> Option<Operator> {
        if self.keyword("IS") {
            let negated = self.keyword("NOT");
            if !self.keyword("NULL") {
                return None;
            }
            return Some(if negated { Operator::IsNotNull } else { Operator::IsNull });
        }
        if self.keyword("LIKE") {
            return Some(Operator::Like);
        }
        if self.keyword("IN") {
            return Some(Operator::In);
        }
        if self.keyword("BETWEEN") {
            return Some(Operator::Between);
        }
        if self.keyword("NOT") {
            if self.keyword("LIKE") {
                return Some(Operator::NotLike);
            }
            if self.keyword("IN") {
                return Some(Operator::NotIn);
            }
            if self.keyword("BETWEEN") {
                return Some(Operator::NotBetween);
            }
            return None;
        }
        if let Some(rest) = self.rest.strip_prefix("!=") {
            self.rest = rest;
            return Some(Operator::NotEqual);
        }
        for operator in [Operator::NotEqual, Operator::LessEqual, Operator::GreaterEqual, Operator::Equal, Operator::Less, Operator::Greater] {
            if let Some(rest) = self.rest.strip_prefix(operator.sql()) {
                self.rest = rest;
                return Some(operator);
            }
        }
        None
    }

    fn sorts(&mut self, grouped: bool) -> Option<Vec<(String, bool)>> {
        let mut sorts: Vec<(String, bool)> = Vec::new();
        loop {
            let column = if grouped { self.identifier() } else { self.column(false).0 };
            if column.is_empty() || sorts.iter().any(|(name, _)| *name == column) || sorts.len() == SORT_LIMIT {
                return None;
            }
            let descending = self.keyword("DESC");
            if !descending {
                self.keyword("ASC");
            }
            sorts.push((column, descending));
            if !self.symbol(b',') {
                return Some(sorts);
            }
        }
    }

    fn identifier(&mut self) -> String {
        self.space();
        let bytes = self.rest.as_bytes();
        let Some(&first) = bytes.first() else { return String::new() };
        if first == b'[' {
            return match self.quoted(b']', 512) {
                Some(value) if valid_identifier(&value) => value,
                _ => String::new(),
            };
        }
        if !identifier_start(first) {
            return String::new();
        }
        let end = 1 + bytes[1..].iter().take_while(|byte| identifier_part(**byte)).count();
        let value = self.rest[..end].to_owned();
        self.rest = &self.rest[end..];
        if !valid_identifier(&value) {
            return String::new();
        }
        // Brackets tell identifiers from the grammar's words.
        match value.to_ascii_uppercase().as_str() {
            "SELECT" | "DISTINCT" | "TOP" | "PERCENT" | "FROM" | "AS" | "WHERE" | "AND" | "OR" | "IS" | "NOT" | "NULL" | "LIKE" | "IN" | "GROUP" | "ORDER"
            | "BY" | "ASC" | "DESC" | "INTO" | "EXEC" | "EXECUTE" | "WITH" => String::new(),
            _ => value,
        }
    }

    fn operand(&mut self) -> Option<Operand> {
        self.space();
        let bytes = self.rest.as_bytes();
        if bytes.is_empty() {
            return None;
        }
        if self.rest.starts_with("{{") {
            return self.parameter();
        }
        // Both spellings bind Unicode text: the value never becomes a literal in the statement.
        if bytes.len() >= 2 && (bytes[0] == b'N' || bytes[0] == b'n') && bytes[1] == b'\'' {
            self.rest = &self.rest[1..];
        }
        let bytes = self.rest.as_bytes();
        if bytes[0] == b'\'' {
            return self.quoted(b'\'', TEXT_BYTES).map(Operand::Text);
        }
        let start = usize::from(bytes[0] == b'-' || bytes[0] == b'+');
        let mut end = start + bytes[start..].iter().take_while(|byte| byte.is_ascii_digit()).count();
        if end > start && end < bytes.len() && bytes[end] == b'.' {
            end += 1;
            end += bytes[end..].iter().take_while(|byte| byte.is_ascii_digit()).count();
            if decimal_shape(&self.rest[..end]).is_none() || end < bytes.len() && identifier_part(bytes[end]) {
                return None;
            }
            let value = Operand::Decimal(self.rest[..end].to_owned());
            self.rest = &self.rest[end..];
            return Some(value);
        }
        if end == start || end < bytes.len() && identifier_part(bytes[end]) {
            return None;
        }
        let value: i64 = self.rest[..end].parse().ok()?;
        self.rest = &self.rest[end..];
        Some(Operand::Int(value))
    }

    fn parameter(&mut self) -> Option<Operand> {
        let site = crate::parameters::site(self.rest, 0)?;
        self.rest = &self.rest[site.end..];
        Some(Operand::Parameter(site.name))
    }

    fn quoted(&mut self, delimiter: u8, max_bytes: usize) -> Option<String> {
        self.rest = &self.rest[1..];
        let mut value = String::new();
        loop {
            let end = self.rest.bytes().position(|byte| byte == delimiter)?;
            if value.len() + end > max_bytes {
                return None;
            }
            value.push_str(&self.rest[..end]);
            self.rest = &self.rest[end + 1..];
            if self.rest.as_bytes().first() != Some(&delimiter) {
                return Some(value);
            }
            if value.len() == max_bytes {
                return None;
            }
            value.push(char::from(delimiter));
            self.rest = &self.rest[1..];
        }
    }
}

/// `parseSQLServerSelect`.
pub(crate) fn parse(input: &str) -> Result<Select, Unsupported> {
    if input.len() > INPUT_BYTES || input.contains('\0') {
        return Err(Unsupported);
    }
    let mut plan = Select::default();
    let mut parser = Parser { rest: input, qualifier: String::new() };
    if !parser.keyword("SELECT") {
        return Err(Unsupported);
    }
    if parser.keyword("TOP") {
        plan.top = Some(parser.top().ok_or(Unsupported)?);
    }
    if let Some(kind) = parser.count_start() {
        plan.counts = parser.count_projection(kind, &[]).ok_or(Unsupported)?;
    } else {
        plan.star = parser.symbol(b'*');
        if !plan.star {
            loop {
                let (column, star) = parser.column(plan.columns.is_empty());
                if star {
                    plan.star = true;
                    break;
                }
                if column.is_empty() || plan.columns.contains(&column) || plan.columns.len() == COLUMN_LIMIT {
                    return Err(Unsupported);
                }
                plan.columns.push(column);
                if !parser.symbol(b',') {
                    break;
                }
                if let Some(kind) = parser.count_start() {
                    if !valid_group_keys(&plan.columns) {
                        return Err(Unsupported);
                    }
                    let keys = plan.columns.clone();
                    plan.counts = parser.count_projection(kind, &keys).ok_or(Unsupported)?;
                    break;
                }
            }
        }
    }
    if !parser.keyword("FROM") {
        return Err(Unsupported);
    }
    plan.schema = parser.identifier();
    if plan.schema.is_empty() || !parser.symbol(b'.') {
        return Err(Unsupported);
    }
    plan.name = parser.identifier();
    // Temporary tables resolve by their own rules.
    if plan.name.is_empty() || plan.name.starts_with('#') {
        return Err(Unsupported);
    }
    let mut alias = String::new();
    if parser.keyword("AS") {
        alias = parser.identifier();
        if alias.is_empty() {
            return Err(Unsupported);
        }
    }
    if parser.keyword("WHERE") {
        if !parser.where_clause(&mut plan, 0) {
            return Err(Unsupported);
        }
        if !plan.tokens.contains(&WhereToken::Or) && !plan.tokens.contains(&WhereToken::Open) {
            plan.tokens.clear();
        }
    }
    let grouped = !plan.counts.is_empty() && !plan.columns.is_empty();
    if parser.keyword("GROUP") {
        let keys = plan.columns.clone();
        if !grouped || !parser.keyword("BY") || !parser.group_keys(&keys) {
            return Err(Unsupported);
        }
    } else if grouped {
        return Err(Unsupported);
    }
    if parser.keyword("ORDER") {
        if !plan.counts.is_empty() && !grouped || !parser.keyword("BY") {
            return Err(Unsupported);
        }
        let sorts = parser.sorts(grouped).ok_or(Unsupported)?;
        if grouped {
            for (column, _) in &sorts {
                if !plan.columns.contains(column) && !plan.counts.iter().any(|count| count.name == *column) {
                    return Err(Unsupported);
                }
            }
        }
        plan.sorts = sorts;
        if parser.keyword("OFFSET") {
            if plan.top.is_some() {
                return Err(Unsupported);
            }
            plan.page = Some(parser.pagination().ok_or(Unsupported)?);
        }
    }
    parser.symbol(b';');
    parser.space();
    if !parser.rest.is_empty() || !parser.qualifier.is_empty() && parser.qualifier != alias {
        return Err(Unsupported);
    }
    Ok(plan)
}

// ---------------------------------------------------------------------------------------------------------------
// Parameters (`prepareSQLServerSelect`).

fn page_count(value: &Operand, minimum: i64) -> Option<i64> {
    match value {
        Operand::Int(count) if (minimum..=MAX_PAGE).contains(count) => Some(*count),
        _ => None,
    }
}

/// A parameter's place in the plan and whether a value fits it.
type Site<'a> = (&'a mut Operand, Box<dyn Fn(&Operand) -> bool>);

/// What a prepared SELECT needs: values for these names, or nothing more.
pub(crate) enum Prepared {
    Ready(Box<Select>),
    Required(Vec<String>),
}

/// `prepareSQLServerSelect`: the plan with every `{{name}}` replaced by its typed value.
pub(crate) fn prepare(statement: &str, values: Option<&BTreeMap<String, crate::parameters::Parameter>>) -> Result<Prepared, Unsupported> {
    let mut plan = parse(statement)?;
    // Each site: the operand and whether a value fits it.
    let mut required: Vec<String> = Vec::new();
    let mut sites: Vec<Site<'_>> = Vec::new();
    let note = |operand: &mut Operand, required: &mut Vec<String>| {
        if let Operand::Parameter(name) = operand
            && !required.contains(name)
        {
            required.push(name.clone());
        }
    };
    for filter in &mut plan.filters {
        let operator = filter.operator;
        let operands: Vec<&mut Operand> = match &mut filter.value {
            Some(FilterValue::Scalar(value)) => vec![value],
            Some(FilterValue::List(list)) => list.iter_mut().collect(),
            Some(FilterValue::Range(bounds)) => bounds.iter_mut().collect(),
            None => Vec::new(),
        };
        for operand in operands {
            if matches!(operand, Operand::Parameter(_)) {
                note(operand, &mut required);
                sites.push((operand, Box::new(move |value| operator.accepts(value))));
            }
        }
    }
    if let Some(page) = &mut plan.page {
        if matches!(page.offset, Operand::Parameter(_)) {
            note(&mut page.offset, &mut required);
            sites.push((&mut page.offset, Box::new(|value| page_count(value, 0).is_some())));
        }
        if let Some(fetch) = &mut page.fetch
            && matches!(fetch, Operand::Parameter(_))
        {
            note(fetch, &mut required);
            sites.push((fetch, Box::new(|value| page_count(value, 1).is_some())));
        }
    }
    if required.len() > 24 || sites.len() > 128 {
        return Err(Unsupported);
    }
    if values.is_none() && !required.is_empty() {
        return Ok(Prepared::Required(required));
    }
    if values.is_some() && required.is_empty() || crate::parameters::script_values(&required, values).is_none() {
        return Err(Unsupported);
    }
    let mut parsed: HashMap<&str, Operand> = HashMap::new();
    if let Some(values) = values {
        for name in &required {
            let value = values.get(name).ok_or(Unsupported)?;
            let typed = crate::parameters::typed(value).map_err(|_| Unsupported)?;
            parsed.insert(
                name,
                match typed {
                    crate::parameters::Typed::Null => Operand::Null,
                    crate::parameters::Typed::Integer(number) => Operand::Int(number),
                    crate::parameters::Typed::Real(number) => Operand::Float(number),
                    crate::parameters::Typed::Boolean(flag) => Operand::Bool(flag),
                    crate::parameters::Typed::Text(text) => Operand::Text(text),
                    _ => return Err(Unsupported),
                },
            );
        }
    }
    for (operand, accepts) in sites {
        let Operand::Parameter(name) = &*operand else { continue };
        let value = parsed.get(name.as_str()).cloned().unwrap_or(Operand::Null);
        if !accepts(&value) {
            return Err(Unsupported);
        }
        *operand = value;
    }
    Ok(Prepared::Ready(Box::new(plan)))
}

// ---------------------------------------------------------------------------------------------------------------
// Building the statement (`buildSQLServerSelect`).

/// A bound value.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Arg {
    Text(String),
    Int(i64),
    Float(f64),
    Real(f32),
    Bool(bool),
}

impl Arg {
    pub(crate) fn param(&self) -> crate::tds::Param<'_> {
        match self {
            Self::Text(text) => crate::tds::Param::Text(text),
            Self::Int(number) => crate::tds::Param::Int(*number),
            Self::Float(number) => crate::tds::Param::Float(*number),
            Self::Real(number) => crate::tds::Param::Real(*number),
            Self::Bool(flag) => crate::tds::Param::Bool(*flag),
        }
    }
}

/// A statement, its named arguments, the grid's column names and the columns left out.
pub(crate) struct Built {
    pub(crate) statement: String,
    pub(crate) arguments: Vec<(String, Arg)>,
    pub(crate) names: Vec<String>,
    pub(crate) hidden: usize,
}

fn projection(column: &ColumnInfo) -> String {
    crate::sqlserver::projection_as(column, &column.name)
}

fn legacy_lob(type_id: i64) -> bool {
    matches!(type_id, 34 | 35 | 99)
}

fn comparable(type_id: i64) -> bool {
    let probe = ColumnInfo { name: String::from("x"), type_id, precision: 0, scale: 0, key: 0, readable: true };
    !projection(&probe).is_empty() && !legacy_lob(type_id)
}

fn text_type(type_id: i64) -> bool {
    matches!(type_id, 167 | 175 | 231 | 239)
}

fn ordered_integer(type_id: i64) -> bool {
    matches!(type_id, 52 | 56 | 127)
}

fn decimal_type(type_id: i64) -> bool {
    matches!(type_id, 106 | 108)
}

fn valid_decimal_column(column: &ColumnInfo) -> bool {
    decimal_type(column.type_id) && (1..=DECIMAL_MAX_PRECISION).contains(&column.precision) && column.scale >= 0 && column.scale <= column.precision
}

fn decimal_fits(column: &ColumnInfo, value: &str) -> bool {
    valid_decimal_column(column) && decimal_shape(value).is_some_and(|(whole, fraction)| whole <= column.precision - column.scale && fraction <= column.scale)
}

fn temporal_fits(type_id: i64, value: &str) -> bool {
    (type_id == 40 || type_id == 42) && temporal_type(value) == type_id
}

fn ordered_fits(column: &ColumnInfo, value: &Operand) -> bool {
    match value {
        Operand::Int(number) => ordered_integer(column.type_id) || decimal_type(column.type_id) && decimal_fits(column, &number.to_string()),
        Operand::Text(text) => temporal_fits(column.type_id, text) || decimal_fits(column, text),
        Operand::Decimal(text) => decimal_fits(column, text),
        _ => false,
    }
}

fn range_bound_fits(column: &ColumnInfo, value: &Operand) -> bool {
    if *value == Operand::Null {
        return ordered_integer(column.type_id) || column.type_id == 40 || column.type_id == 42 || valid_decimal_column(column);
    }
    ordered_fits(column, value)
}

fn equality_fits(column: &ColumnInfo, value: &Operand) -> bool {
    let type_id = column.type_id;
    match value {
        Operand::Null => !decimal_type(type_id) || valid_decimal_column(column),
        Operand::Bool(_) => type_id == 104,
        Operand::Float(number) => number.is_finite() && (type_id == 62 || type_id == 59 && number.abs() <= f64::from(f32::MAX)),
        Operand::Int(_) => matches!(type_id, 48 | 52 | 56 | 60 | 104 | 106 | 108 | 122 | 127),
        Operand::Decimal(text) => decimal_fits(column, text),
        Operand::Text(text) => match type_id {
            // SQL Server quietly cuts longer text to a GUID.
            36 => text.len() == 36 && crate::data_scan::canonical_uuid(&text.to_ascii_lowercase()),
            106 | 108 => decimal_fits(column, text),
            _ => text_type(type_id) || temporal_fits(type_id, text),
        },
        Operand::Parameter(_) => false,
    }
}

/// `sqlServerSelectPredicateFits`.
fn predicate_fits(column: &ColumnInfo, filter: &Filter) -> bool {
    match (filter.operator, &filter.value) {
        (Operator::IsNull | Operator::IsNotNull, value) => value.is_none(),
        (Operator::Less | Operator::LessEqual | Operator::Greater | Operator::GreaterEqual, Some(FilterValue::Scalar(value))) => ordered_fits(column, value),
        (Operator::Between | Operator::NotBetween, Some(FilterValue::Range([low, high]))) => range_bound_fits(column, low) && range_bound_fits(column, high),
        (Operator::Equal | Operator::NotEqual, Some(FilterValue::Scalar(value))) => equality_fits(column, value),
        (Operator::In | Operator::NotIn, Some(FilterValue::List(list))) => {
            !list.is_empty() && list.len() <= LIST_LIMIT && list.iter().all(|value| equality_fits(column, value))
        }
        (Operator::Like | Operator::NotLike, Some(FilterValue::Scalar(value))) => text_type(column.type_id) && filter.operator.accepts(value),
        _ => false,
    }
}

/// `sqlServerSelectOperandSQL`: the operand converted to the column's type where SQL Server would not.
fn operand_sql(column: &ColumnInfo, operand: &str, value: &Operand) -> String {
    match column.type_id {
        40 => format!("CONVERT(date,{operand},23)"),
        42 => format!("CONVERT(datetime2(7),{operand},126)"),
        36 => format!("CONVERT(uniqueidentifier,{operand})"),
        // Integers stay integers: equality may still compare against integers out of the column's range.
        106 | 108 if !matches!(value, Operand::Int(_)) => format!("CONVERT(decimal({},{}),{operand})", column.precision, column.scale),
        _ => operand.to_owned(),
    }
}

fn operand(parameter: &str, column: &ColumnInfo, value: &Operand) -> Result<(String, Arg), Unsupported> {
    let arg = match value {
        Operand::Int(number) => Arg::Int(*number),
        Operand::Text(text) | Operand::Decimal(text) => Arg::Text(text.clone()),
        Operand::Float(number) if column.type_id == 59 => Arg::Real(*number as f32),
        Operand::Float(number) => Arg::Float(*number),
        Operand::Bool(flag) => Arg::Bool(*flag),
        Operand::Null | Operand::Parameter(_) => return Err(Unsupported),
    };
    Ok((operand_sql(column, &format!("@{parameter}"), value), arg))
}

fn bind_operands(index: usize, column: &ColumnInfo, values: &[Operand], args: &mut Vec<(String, Arg)>) -> Result<Vec<String>, Unsupported> {
    let mut operands = Vec::with_capacity(values.len());
    for (position, value) in values.iter().enumerate() {
        if *value == Operand::Null {
            // NULL stays inside IN and BETWEEN for SQL Server's three-valued logic.
            operands.push(operand_sql(column, "NULL", value));
            continue;
        }
        let name = format!("term{index}_{position}");
        let (sql, arg) = operand(&name, column, value)?;
        operands.push(sql);
        args.push((name, arg));
    }
    Ok(operands)
}

type Known = HashMap<String, ColumnInfo>;

/// The predicates, the ORDER BY terms and the arguments.
type BrowseClauses = (Vec<String>, Vec<String>, Vec<(String, Arg)>);

/// The WHERE text, the ORDER BY terms and the arguments.
type Clauses = (String, Vec<String>, Vec<(String, Arg)>);

/// `sqlServerSelectColumns`: the readable, projectable columns by name and the projected names.
fn select_columns(plan: &Select, columns: &[ColumnInfo]) -> Result<(Known, Vec<String>), Unsupported> {
    if !valid_identifier(&plan.schema) || !valid_identifier(&plan.name) {
        return Err(Unsupported);
    }
    let mut known = Known::new();
    let mut projected = Vec::new();
    for column in columns {
        if !column.readable || !valid_identifier(&column.name) || projection(column).is_empty() {
            if plan.star {
                return Err(Unsupported);
            }
            continue;
        }
        if known.contains_key(&column.name) {
            return Err(Unsupported);
        }
        known.insert(column.name.clone(), column.clone());
        if plan.star {
            projected.push(column.name.clone());
        }
    }
    if !plan.counts.is_empty() {
        return Ok((known, Vec::new()));
    }
    if !plan.star {
        projected = plan.columns.clone();
    }
    if projected.is_empty() {
        return Err(Unsupported);
    }
    let mut seen = std::collections::HashSet::new();
    for name in &projected {
        if !known.contains_key(name) || !seen.insert(name) {
            return Err(Unsupported);
        }
    }
    Ok((known, projected))
}

/// `sqlServerSelectClauses`: the WHERE text, the ORDER BY terms and the arguments.
fn clauses(plan: &Select, known: &Known) -> Result<Clauses, Unsupported> {
    let mut predicates = Vec::new();
    let mut args = Vec::new();
    for (index, filter) in plan.filters.iter().enumerate() {
        let column = known.get(&filter.column).ok_or(Unsupported)?;
        if !predicate_fits(column, filter) {
            return Err(Unsupported);
        }
        let identifier = format!("[cy_src].{}", quote(&column.name));
        let operator = filter.operator.sql();
        match &filter.value {
            None => predicates.push(format!("{identifier} {operator}")),
            Some(FilterValue::List(values)) => {
                let operands = bind_operands(index, column, values, &mut args)?;
                predicates.push(format!("{identifier} {operator} ({})", operands.join(",")));
            }
            Some(FilterValue::Range(values)) => {
                let operands = bind_operands(index, column, values, &mut args)?;
                predicates.push(format!("{identifier} {operator} {} AND {}", operands[0], operands[1]));
            }
            // WHERE keeps only true rows: false in place of UNKNOWN matches the same rows under AND and OR.
            Some(FilterValue::Scalar(Operand::Null)) => predicates.push("1=0".into()),
            Some(FilterValue::Scalar(value)) => {
                let name = format!("term{index}");
                let (sql, arg) = operand(&name, column, value)?;
                predicates.push(format!("{identifier} {operator} {sql}"));
                args.push((name, arg));
            }
        }
    }
    let mut order = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for (name, descending) in &plan.sorts {
        let column = known.get(name).ok_or(Unsupported)?;
        if !seen.insert(name) || legacy_lob(column.type_id) {
            return Err(Unsupported);
        }
        // The qualified column orders by the whole value, not the clipped projection.
        order.push(format!("[cy_src].{}{}", quote(&column.name), if *descending { " DESC" } else { " ASC" }));
    }
    Ok((where_sql(&plan.tokens, predicates)?, order, args))
}

fn where_sql(tokens: &[WhereToken], predicates: Vec<String>) -> Result<String, Unsupported> {
    if tokens.is_empty() {
        return Ok(predicates.join(" AND "));
    }
    let mut predicates = predicates.into_iter();
    let mut text = String::new();
    for token in tokens {
        match token {
            WhereToken::Predicate => text.push_str(&predicates.next().ok_or(Unsupported)?),
            WhereToken::And => text.push_str(" AND "),
            WhereToken::Or => text.push_str(" OR "),
            WhereToken::Open => text.push('('),
            WhereToken::Close => text.push(')'),
        }
    }
    if predicates.next().is_some() {
        return Err(Unsupported);
    }
    Ok(text)
}

fn with_clauses(statement: String, where_text: &str, order: &[String], pagination: &str) -> String {
    let mut statement = statement;
    if !where_text.is_empty() {
        statement.push_str(" WHERE ");
        statement.push_str(where_text);
    }
    if !order.is_empty() {
        statement.push_str(" ORDER BY ");
        statement.push_str(&order.join(","));
    }
    statement.push_str(pagination);
    statement.push_str(" OPTION (EXPAND VIEWS)");
    statement
}

fn bind_top(plan: &Select, default_limit: i64, args: &mut Vec<(String, Arg)>) -> Result<String, Unsupported> {
    let Some(top) = plan.top else { return Ok(default_limit.to_string()) };
    if !(0..=MAX_TOP).contains(&top) {
        return Err(Unsupported);
    }
    args.push(("cy_top".into(), Arg::Int(top.min(default_limit))));
    Ok("@cy_top".into())
}

/// `bindRowLimit`: a `TOP` prefix, or an `OFFSET … FETCH` suffix for an ordered page.
fn bind_row_limit(plan: &Select, max_rows: i64, order: &[String], args: &mut Vec<(String, Arg)>) -> Result<(String, String), Unsupported> {
    let Some(page) = &plan.page else {
        let top = bind_top(plan, max_rows, args)?;
        return Ok((format!("TOP ({top}) "), String::new()));
    };
    let offset = page_count(&page.offset, 0).ok_or(Unsupported)?;
    if plan.top.is_some() || order.is_empty() {
        return Err(Unsupported);
    }
    let mut fetch = max_rows;
    if let Some(value) = &page.fetch {
        fetch = fetch.min(page_count(value, 1).ok_or(Unsupported)?);
    }
    args.push(("cy_offset".into(), Arg::Int(offset)));
    args.push(("cy_fetch".into(), Arg::Int(fetch)));
    Ok((String::new(), " OFFSET @cy_offset ROWS FETCH NEXT @cy_fetch ROWS ONLY".into()))
}

/// `buildSQLServerSelect`.
pub(crate) fn build(plan: &Select, columns: &[ColumnInfo]) -> Result<Built, Unsupported> {
    if !plan.counts.is_empty() {
        return build_count(plan, columns, false);
    }
    let (known, projected) = select_columns(plan, columns)?;
    if !plan.star && projected.len() > COLUMN_LIMIT {
        return Err(Unsupported);
    }
    let visible: Vec<String> = projected.iter().take(COLUMN_LIMIT).cloned().collect();
    let projections: Vec<String> = visible.iter().map(|name| projection(&known[name])).collect();
    let (where_text, order, mut args) = clauses(plan, &known)?;
    let (prefix, suffix) = bind_row_limit(plan, QUERY_LIMIT + 1, &order, &mut args)?;
    let statement = format!("SELECT {prefix}{} FROM {}.{} AS [cy_src]", projections.join(","), quote(&plan.schema), quote(&plan.name));
    Ok(Built { statement: with_clauses(statement, &where_text, &order, &suffix), arguments: args, hidden: projected.len() - visible.len(), names: visible })
}

fn build_count(plan: &Select, columns: &[ColumnInfo], export: bool) -> Result<Built, Unsupported> {
    let grouped = !plan.columns.is_empty();
    if plan.counts.is_empty()
        || plan.counts.len() > COUNT_LIMIT
        || plan.star
        || grouped && !valid_group_keys(&plan.columns)
        || !grouped && (!plan.sorts.is_empty() || plan.page.is_some())
    {
        return Err(Unsupported);
    }
    let (known, _) = select_columns(plan, columns)?;
    let mut readable: HashMap<&str, i64> = HashMap::new();
    for column in columns {
        if !column.readable || !valid_identifier(&column.name) {
            continue;
        }
        if readable.insert(&column.name, column.type_id).is_some() {
            return Err(Unsupported);
        }
    }
    if readable.is_empty() {
        return Err(Unsupported);
    }
    let mut projections = Vec::with_capacity(plan.counts.len() + 1);
    let mut names = Vec::with_capacity(plan.counts.len());
    for (index, count) in plan.counts.iter().enumerate() {
        if !valid_count_name(&count.name, &plan.columns, &plan.counts[..index]) {
            return Err(Unsupported);
        }
        let mut operand = String::from("*");
        if !count.column.is_empty() {
            let type_id = *readable.get(count.column.as_str()).ok_or(Unsupported)?;
            if legacy_lob(type_id) || count.distinct && !comparable(type_id) {
                return Err(Unsupported);
            }
            operand = format!("[cy_src].{}", quote(&count.column));
        }
        if count.distinct {
            if count.column.is_empty() {
                return Err(Unsupported);
            }
            operand = format!("DISTINCT {operand}");
        }
        projections.push(format!("{}({operand})", count.kind.sql()));
        names.push(count.name.clone());
    }
    if grouped {
        return build_grouped_count(plan, &known, &projections, export);
    }
    for (projection, name) in projections.iter_mut().zip(&names) {
        projection.push_str(&format!(" AS {}", quote(name)));
    }
    if export {
        // A count is one bounded scalar: the stream keeps its shape guard without the row size guard.
        projections.push(format!("CAST(0 AS bit) AS {}", quote(EXPORT_SENTINEL)));
    }
    let (where_text, order, mut args) = clauses(plan, &known)?;
    let top = bind_top(plan, 1, &mut args)?;
    let statement = format!("SELECT TOP ({top}) {} FROM {}.{} AS [cy_src]", projections.join(","), quote(&plan.schema), quote(&plan.name));
    Ok(Built { statement: with_clauses(statement, &where_text, &order, ""), arguments: args, names, hidden: 0 })
}

fn build_grouped_count(plan: &Select, known: &Known, counts: &[String], export: bool) -> Result<Built, Unsupported> {
    let (mut inner, mut keys, mut names) = (Vec::new(), Vec::new(), Vec::new());
    let mut fields: Vec<ColumnInfo> = Vec::new();
    let mut add = |expression: String, name: &str, type_id: i64| {
        // Ordinal names keep the derived table unambiguous even when the collation folds the user's names together.
        let alias = format!("cy_value{}", fields.len());
        inner.push(format!("{expression} AS {}", quote(&alias)));
        fields.push(ColumnInfo { name: alias, type_id, precision: 0, scale: 0, key: 0, readable: true });
        names.push(name.to_owned());
    };
    for key in &plan.columns {
        let column = known.get(key).filter(|column| comparable(column.type_id)).ok_or(Unsupported)?;
        let raw = format!("[cy_src].{}", quote(&column.name));
        add(raw.clone(), key, column.type_id);
        keys.push(raw);
    }
    for (count, expression) in plan.counts.iter().zip(counts) {
        // COUNT returns int and COUNT_BIG bigint.
        add(expression.clone(), &count.name, if count.kind == CountKind::RowsBig { 127 } else { 56 });
    }
    if plan.sorts.len() > SORT_LIMIT {
        return Err(Unsupported);
    }
    let mut order = Vec::new();
    let mut sorted = vec![false; fields.len()];
    for (name, descending) in &plan.sorts {
        let index = names.iter().position(|candidate| candidate == name).ok_or(Unsupported)?;
        if sorted[index] {
            return Err(Unsupported);
        }
        order.push(format!("[cy_src].{}{}", quote(&fields[index].name), if *descending { " DESC" } else { " ASC" }));
        sorted[index] = true;
    }
    for index in 0..plan.columns.len() {
        if !sorted[index] {
            order.push(format!("[cy_src].{} ASC", quote(&fields[index].name)));
        }
    }
    // Source rows are filtered by real columns; the sorts above resolve against the grouped projection.
    let mut filtered = plan.clone();
    filtered.sorts.clear();
    let (where_text, _, mut args) = clauses(&filtered, known)?;
    let max_rows = if export { i64::from(crate::export::MAX_ROWS) + 1 } else { QUERY_LIMIT + 1 };
    let (prefix, suffix) = bind_row_limit(plan, max_rows, &order, &mut args)?;
    let mut relation = format!("SELECT {} FROM {}.{} AS [cy_src]", inner.join(","), quote(&plan.schema), quote(&plan.name));
    if !where_text.is_empty() {
        relation.push_str(&format!(" WHERE {where_text}"));
    }
    let relation = format!("({relation} GROUP BY {}) AS [cy_src]", keys.join(","));
    if export {
        let statement = guarded_select(&prefix, &relation, &fields, &names);
        return Ok(Built { statement: with_clauses(statement, "", &order, &suffix), arguments: args, names, hidden: 0 });
    }
    let projections: Vec<String> = fields.iter().zip(&names).map(|(field, name)| crate::sqlserver::projection_as(field, name)).collect();
    let statement = format!("SELECT {prefix}{} FROM {relation}", projections.join(","));
    Ok(Built { statement: with_clauses(statement, "", &order, &suffix), arguments: args, names, hidden: 0 })
}

// ---------------------------------------------------------------------------------------------------------------
// Exporting (`buildSQLServerExport`).

/// The name of the export's last column, true when a row is too large to export.
pub(crate) const SENTINEL: &str = EXPORT_SENTINEL;
const EXPORT_CELL_BYTES: usize = 512 * 1024;
const EXPORT_ROW_BYTES: usize = 2 * 1024 * 1024;

impl Select {
    /// Every column of a table, as a relation export reads it.
    pub(crate) fn star(schema: &str, name: &str) -> Self {
        Self { schema: schema.to_owned(), name: name.to_owned(), star: true, ..Self::default() }
    }
}

/// The grid's settings for a relation export: filters, sorts and a search, from the first page.
#[derive(Debug, Clone, Default)]
pub(crate) struct ExportBrowse {
    pub(crate) filters: Vec<(String, String)>,
    pub(crate) sorts: Vec<(String, bool)>,
    pub(crate) search: String,
}

impl ExportBrowse {
    /// `validSQLServerExportBrowse`.
    pub(crate) fn from_browse(browse: &crate::browse::Browse) -> Option<Self> {
        let valid_search = |text: &str| text.len() <= 256 && !text.contains('\0');
        if browse.page != 0 || browse.filters.len() > FILTER_LIMIT || browse.sorts.len() > SORT_LIMIT || !valid_search(&browse.search) {
            return None;
        }
        let mut settings = Self { search: browse.search.clone(), ..Self::default() };
        for filter in &browse.filters {
            if !valid_identifier(&filter.column) || filter.value.is_empty() || !valid_search(&filter.value) {
                return None;
            }
            settings.filters.push((filter.column.clone(), filter.value.clone()));
        }
        for sort in &browse.sorts {
            if !valid_identifier(&sort.column) || settings.sorts.iter().any(|(column, _)| *column == sort.column) {
                return None;
            }
            settings.sorts.push((sort.column.clone(), sort.descending));
        }
        Some(settings)
    }
}

/// `sqlServerExportValue`: the column as the export reads it, text as Unicode and money as a decimal.
fn export_value(column: &ColumnInfo) -> String {
    let name = format!("[cy_src].{}", quote(&column.name));
    match column.type_id {
        35 | 99 | 167 | 175 | 231 | 239 => format!("CONVERT(nvarchar(max),{name})"),
        34 | 165 | 173 | 189 => format!("CONVERT(varbinary(max),{name})"),
        36 => format!("CONVERT(char(36),{name})"),
        60 => format!("CONVERT(decimal(19,4),{name})"),
        122 => format!("CONVERT(decimal(10,4),{name})"),
        _ => name,
    }
}

/// `sqlServerGuardedExportSelect`: every value withheld when one is too large, which the sentinel column says.
fn guarded_select(prefix: &str, relation: &str, fields: &[ColumnInfo], names: &[String]) -> String {
    let mut projection = Vec::with_capacity(names.len() + 1);
    let mut sizes = Vec::with_capacity(names.len());
    let mut conditions = Vec::with_capacity(names.len() + 1);
    for (field, name) in fields.iter().zip(names) {
        let value = export_value(field);
        let size = format!("COALESCE(CONVERT(bigint,DATALENGTH({value})),0)");
        conditions.push(format!("{size}>{EXPORT_CELL_BYTES}"));
        sizes.push(size);
        projection.push(format!("CASE WHEN [cy_guard].[oversized]=0 THEN {value} END AS {}", quote(name)));
    }
    conditions.push(format!("({})>{EXPORT_ROW_BYTES}", sizes.join("+")));
    projection.push(format!("[cy_guard].[oversized] AS {}", quote(EXPORT_SENTINEL)));
    format!(
        "SELECT {prefix}{} FROM {relation} CROSS APPLY (VALUES (CAST(CASE WHEN {} THEN 1 ELSE 0 END AS bit))) AS [cy_guard]([oversized])",
        projection.join(","),
        conditions.join(" OR ")
    )
}

/// `sqlServerExportBrowseClauses`: the grid's filters and search as predicates, its sorts, then the primary key.
fn export_browse_clauses(browse: &ExportBrowse, known: &Known) -> Result<BrowseClauses, Unsupported> {
    let mut predicates = Vec::new();
    let mut args = Vec::new();
    for (index, (column, value)) in browse.filters.iter().enumerate() {
        let column = known.get(column).filter(|column| !crate::sqlserver::binary(column.type_id)).ok_or(Unsupported)?;
        let parameter = format!("term{index}");
        predicates.push(format!("CHARINDEX(@{parameter},CONVERT(nvarchar(max),[cy_src].{}) COLLATE Latin1_General_100_CI_AS_SC)>0", quote(&column.name)));
        args.push((parameter, Arg::Text(value.clone())));
    }
    if !browse.search.is_empty() {
        let mut searchable: Vec<&String> = known.iter().filter(|(_, column)| !crate::sqlserver::binary(column.type_id)).map(|(name, _)| name).collect();
        searchable.sort();
        if searchable.is_empty() {
            return Err(Unsupported);
        }
        let matches: Vec<String> = searchable
            .iter()
            .map(|name| format!("CHARINDEX(@row_search,CONVERT(nvarchar(max),[cy_src].{}) COLLATE Latin1_General_100_CI_AS_SC)>0", quote(name)))
            .collect();
        predicates.push(format!("({})", matches.join(" OR ")));
        args.push(("row_search".into(), Arg::Text(browse.search.clone())));
    }
    let mut order = Vec::new();
    let mut sorted = std::collections::HashSet::new();
    for (name, descending) in &browse.sorts {
        let column = known.get(name).filter(|column| !legacy_lob(column.type_id)).ok_or(Unsupported)?;
        order.push(format!("[cy_src].{}{}", quote(&column.name), if *descending { " DESC" } else { " ASC" }));
        sorted.insert(column.name.as_str());
    }
    let keys: HashMap<i64, &str> = known.values().filter(|column| column.key > 0).map(|column| (column.key, column.name.as_str())).collect();
    for position in 1..=keys.len() as i64 {
        let Some(name) = keys.get(&position) else { break };
        if !sorted.contains(name) {
            order.push(format!("[cy_src].{} ASC", quote(name)));
        }
    }
    Ok((predicates, order, args))
}

/// `buildSQLServerExport`: the guarded statement, its arguments and the exported names.
pub(crate) fn build_export(plan: &Select, columns: &[ColumnInfo], browse: Option<&ExportBrowse>) -> Result<Built, Unsupported> {
    if !plan.counts.is_empty() {
        if browse.is_some() {
            return Err(Unsupported);
        }
        return build_count(plan, columns, true);
    }
    let (known, names) = select_columns(plan, columns)?;
    if names.len() > crate::export::MAX_FIELDS {
        return Err(Unsupported);
    }
    let (where_text, order, mut args) = match browse {
        None => clauses(plan, &known)?,
        Some(browse) => {
            if plan.page.is_some() {
                return Err(Unsupported);
            }
            let (predicates, order, args) = export_browse_clauses(browse, &known)?;
            (predicates.join(" AND "), order, args)
        }
    };
    let (prefix, suffix) = bind_row_limit(plan, i64::from(crate::export::MAX_ROWS) + 1, &order, &mut args)?;
    let fields: Vec<ColumnInfo> = names.iter().map(|name| known[name].clone()).collect();
    let relation = format!("{}.{} AS [cy_src]", quote(&plan.schema), quote(&plan.name));
    let statement = guarded_select(&prefix, &relation, &fields, &names);
    Ok(Built { statement: with_clauses(statement, &where_text, &order, &suffix), arguments: args, names, hidden: 0 })
}

// ---------------------------------------------------------------------------------------------------------------
// Explaining (`sqlServerShowplanBatch`, `summarizeSQLServerShowplan`).

/// The SELECT as one batch with every argument written as a typed constant, for SHOWPLAN.
pub(crate) fn showplan_batch(statement: &str, arguments: &[(String, Arg)]) -> Result<String, Unsupported> {
    if !statement.starts_with("SELECT ") || !statement.ends_with(" OPTION (EXPAND VIEWS)") || arguments.len() > FILTER_LIMIT * LIST_LIMIT + 3 {
        return Err(Unsupported);
    }
    let mut bindings: HashMap<&str, String> = HashMap::new();
    for (name, value) in arguments {
        if bindings.contains_key(name.as_str()) {
            return Err(Unsupported);
        }
        let constant = showplan_constant(name, value).ok_or(Unsupported)?;
        bindings.insert(name, constant);
    }
    let bytes = statement.as_bytes();
    let mut batch = String::with_capacity(statement.len());
    let mut index = 0;
    while index < bytes.len() {
        let start = index;
        index += 1;
        match bytes[start] {
            b'[' => {
                index = identifier_end(bytes, index).ok_or(Unsupported)?;
                batch.push_str(&statement[start..index]);
            }
            b'@' => {
                while index < bytes.len() && identifier_part(bytes[index]) {
                    index += 1;
                }
                batch.push_str(&bindings.remove(&statement[start + 1..index]).ok_or(Unsupported)?);
            }
            byte if identifier_part(byte) || b" (),.<>!=*".contains(&byte) => batch.push(char::from(byte)),
            _ => return Err(Unsupported),
        }
    }
    if !bindings.is_empty() {
        return Err(Unsupported);
    }
    Ok(batch)
}

fn identifier_end(bytes: &[u8], mut index: usize) -> Option<usize> {
    while index < bytes.len() {
        if bytes[index] != b']' {
            index += 1;
            continue;
        }
        index += 1;
        if index == bytes.len() || bytes[index] != b']' {
            return Some(index);
        }
        index += 1;
    }
    None
}

fn showplan_constant(name: &str, value: &Arg) -> Option<String> {
    if let "cy_top" | "cy_offset" | "cy_fetch" = name {
        let Arg::Int(count) = value else { return None };
        return page_count(&Operand::Int(*count), i64::from(name == "cy_fetch")).map(|count| count.to_string());
    }
    let term = name.strip_prefix("term")?;
    let slot = |text: &str, limit: usize| text.parse::<usize>().ok().filter(|index| *index < limit && index.to_string() == text).is_some();
    let valid = match term.split_once('_') {
        Some((filter, member)) => slot(filter, FILTER_LIMIT) && slot(member, LIST_LIMIT),
        None => slot(term, FILTER_LIMIT),
    };
    if !valid {
        return None;
    }
    Some(match value {
        Arg::Int(number) => format!("CONVERT(bigint,{number})"),
        Arg::Text(text) => {
            if text.len() > 4096 || text.contains('\0') {
                return None;
            }
            let units: Vec<u16> = text.encode_utf16().collect();
            let hex: String = units.iter().flat_map(|unit| unit.to_le_bytes()).map(|byte| format!("{byte:02x}")).collect();
            let width = if units.len() <= 4000 { units.len().max(1).to_string() } else { "max".into() };
            format!("CONVERT(nvarchar({width}),0x{hex})")
        }
        Arg::Real(number) => format!("CONVERT(real,{})", exponent(f64::from(*number))?),
        Arg::Float(number) => format!("CONVERT(float,{})", exponent(*number)?),
        Arg::Bool(flag) => format!("CONVERT(bit,{})", u8::from(*flag)),
    })
}

/// `strconv.FormatFloat(value, 'e', -1, 64)`.
fn exponent(value: f64) -> Option<String> {
    if !value.is_finite() {
        return None;
    }
    let text = format!("{value:e}");
    let (mantissa, power) = text.split_once('e')?;
    let power: i32 = power.parse().ok()?;
    Some(format!("{mantissa}e{}{:02}", if power < 0 { '-' } else { '+' }, power.abs()))
}

const SHOWPLAN_SPACE: &str = "http://schemas.microsoft.com/sqlserver/2004/07/showplan";
const SHOWPLAN_MAX_BYTES: usize = 256 * 1024;
const SHOWPLAN_MAX_DEPTH: usize = 128;
const SHOWPLAN_MAX_ROWS: usize = 200;

/// `errSQLServerShowplan`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BadPlan;

/// `summarizeSQLServerShowplan`: one row per plan operator with its parent, operators and estimates.
pub(crate) fn summarize_showplan(document: &str) -> Result<crate::postgres::Grid, BadPlan> {
    if document.is_empty() || document.len() > SHOWPLAN_MAX_BYTES {
        return Err(BadPlan);
    }
    let text = |text: String| crate::values::Value { kind: "text", text };
    let mut grid = crate::postgres::Grid {
        columns: ["Node", "Parent", "Physical operator", "Logical operator", "Estimated rows", "Estimated subtree cost"].map(String::from).to_vec(),
        rows: Vec::new(),
        more_rows: false,
        hidden_columns: 0,
    };
    let mut ancestors: Vec<(usize, String)> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let (mut depth, mut statement, mut plan) = (0usize, 0usize, 0usize);
    let (mut root_seen, mut statement_seen, mut plan_seen, mut declaration_seen) = (false, false, false, false);
    let mut reader = xml::Reader::new(document.strip_prefix('\u{feff}').unwrap_or(document));
    while let Some(token) = reader.next().map_err(|_| BadPlan)? {
        match token {
            xml::Token::Start { space, local, attributes } => {
                depth += 1;
                if depth > SHOWPLAN_MAX_DEPTH || space != SHOWPLAN_SPACE {
                    return Err(BadPlan);
                }
                if depth == 1 {
                    if root_seen || local != "ShowPlanXML" {
                        return Err(BadPlan);
                    }
                    root_seen = true;
                }
                match local.as_str() {
                    "StmtSimple" => {
                        if statement_seen || attribute(&attributes, "StatementType") != "SELECT" {
                            return Err(BadPlan);
                        }
                        (statement, statement_seen) = (depth, true);
                    }
                    "QueryPlan" => {
                        if plan_seen || statement == 0 || depth != statement + 1 {
                            return Err(BadPlan);
                        }
                        (plan, plan_seen) = (depth, true);
                    }
                    "RunTimeInformation" | "RunTimeCountersPerThread" | "QueryTimeStats" | "WaitStats" | "RunTimePartitionSummary" => return Err(BadPlan),
                    "RelOp" => {
                        if plan == 0 || grid.rows.len() == SHOWPLAN_MAX_ROWS || ancestors.is_empty() && !grid.rows.is_empty() {
                            return Err(BadPlan);
                        }
                        let parent = match ancestors.last() {
                            Some((_, id)) => text(id.clone()),
                            None => crate::values::Value { kind: "null", text: String::new() },
                        };
                        let row = showplan_row(&attributes, parent).ok_or(BadPlan)?;
                        if !seen.insert(row[0].text.clone()) {
                            return Err(BadPlan);
                        }
                        ancestors.push((depth, row[0].text.clone()));
                        grid.rows.push(row);
                    }
                    _ => {}
                }
            }
            xml::Token::End => {
                if depth == statement {
                    statement = 0;
                }
                if depth == plan {
                    plan = 0;
                }
                if ancestors.last().is_some_and(|(ancestor, _)| *ancestor == depth) {
                    ancestors.pop();
                }
                depth -= 1;
            }
            xml::Token::Directive => return Err(BadPlan),
            xml::Token::Declaration { target } => {
                if target != "xml" || depth != 0 || root_seen || declaration_seen {
                    return Err(BadPlan);
                }
                declaration_seen = true;
            }
            xml::Token::Text(content) => {
                if depth == 0 && !content.trim_matches(|char: char| char.is_whitespace()).is_empty() {
                    return Err(BadPlan);
                }
            }
            xml::Token::Comment => {}
        }
    }
    if depth != 0 || grid.rows.is_empty() {
        return Err(BadPlan);
    }
    Ok(grid)
}

/// The value of an attribute without a namespace that appears once, else empty.
fn attribute<'a>(attributes: &'a [(String, String, String)], name: &str) -> &'a str {
    let mut found = None;
    for (space, local, value) in attributes {
        if space.is_empty() && local == name {
            if found.is_some() {
                return "";
            }
            found = Some(value.as_str());
        }
    }
    found.unwrap_or_default()
}

fn showplan_row(attributes: &[(String, String, String)], parent: crate::values::Value) -> Option<Vec<crate::values::Value>> {
    let text = |text: &str| crate::values::Value { kind: "text", text: text.to_owned() };
    let id = attribute(attributes, "NodeId");
    let number: u32 = id.parse().ok().filter(|number| *number < 1 << 31)?;
    if number.to_string() != id {
        return None;
    }
    let mut row = vec![text(id), parent];
    for name in ["PhysicalOp", "LogicalOp"] {
        let operator = attribute(attributes, name);
        if operator.is_empty() || operator.len() > 80 || operator.chars().any(|char| !(' '..='~').contains(&char)) {
            return None;
        }
        row.push(text(operator));
    }
    for name in ["EstimateRows", "EstimatedTotalSubtreeCost"] {
        let value = attribute(attributes, name);
        if value.len() > 40 || value.contains(['_', 'x', 'X', 'p', 'P']) {
            return None;
        }
        let estimate = go_parse_float(value)?;
        if estimate < 0.0 || !estimate.is_finite() {
            return None;
        }
        row.push(text(value));
    }
    Some(row)
}

/// `strconv.ParseFloat(text, 64)` for decimal text: Go also reads `inf`, `infinity` and `nan` in any case, which
/// the caller refuses anyway.
fn go_parse_float(text: &str) -> Option<f64> {
    let lower = text.to_ascii_lowercase();
    let unsigned = lower.trim_start_matches(['+', '-']);
    if matches!(unsigned, "inf" | "infinity" | "nan") {
        return Some(f64::NAN);
    }
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit() || b"+-.eE".contains(&byte)) {
        return None;
    }
    let number: f64 = text.parse().ok()?;
    // Go reports a value too large for float64 as an error.
    number.is_finite().then_some(number)
}

/// A small XML reader for SHOWPLAN documents, with the tokens and the checks `encoding/xml` makes.
mod xml {
    pub(super) enum Token {
        /// An element's resolved namespace, local name and its attributes as (namespace prefix or URL, local, value).
        Start {
            space: String,
            local: String,
            attributes: Vec<(String, String, String)>,
        },
        End,
        Text(String),
        Comment,
        Declaration {
            target: String,
        },
        Directive,
    }

    #[derive(Debug)]
    pub(super) struct Malformed;

    pub(super) struct Reader<'a> {
        rest: &'a str,
        /// Open elements: their raw names and the namespace bindings they made.
        stack: Vec<(String, usize)>,
        namespaces: Vec<(String, String)>,
        pending_end: bool,
        started: bool,
    }

    fn name_start(char: char) -> bool {
        char == '_' || char == ':' || char.is_alphabetic()
    }

    fn name_part(char: char) -> bool {
        name_start(char) || char.is_alphanumeric() || char == '-' || char == '.' || char == '\u{b7}'
    }

    impl<'a> Reader<'a> {
        pub(super) fn new(document: &'a str) -> Self {
            Self { rest: document, stack: Vec::new(), namespaces: Vec::new(), pending_end: false, started: false }
        }

        fn lookup(&self, prefix: &str) -> Option<String> {
            self.namespaces.iter().rev().find(|(name, _)| name == prefix).map(|(_, url)| url.clone())
        }

        fn name(&mut self) -> Result<String, Malformed> {
            let mut chars = self.rest.char_indices();
            match chars.next() {
                Some((_, char)) if name_start(char) => {}
                _ => return Err(Malformed),
            }
            let end = chars.find(|(_, char)| !name_part(*char)).map_or(self.rest.len(), |(index, _)| index);
            let name = self.rest[..end].to_owned();
            self.rest = &self.rest[end..];
            Ok(name)
        }

        fn space(&mut self) {
            self.rest = self.rest.trim_start_matches([' ', '\t', '\r', '\n']);
        }

        fn split(name: &str) -> (&str, &str) {
            match name.split_once(':') {
                Some((prefix, local)) if !prefix.is_empty() && !local.is_empty() => (prefix, local),
                _ => ("", name),
            }
        }

        pub(super) fn next(&mut self) -> Result<Option<Token>, Malformed> {
            if self.pending_end {
                self.pending_end = false;
                self.close();
                return Ok(Some(Token::End));
            }
            if self.rest.is_empty() {
                return if self.stack.is_empty() { Ok(None) } else { Err(Malformed) };
            }
            if !self.rest.starts_with('<') {
                let end = self.rest.find('<').unwrap_or(self.rest.len());
                let text = unescape(&self.rest[..end])?;
                self.rest = &self.rest[end..];
                return Ok(Some(Token::Text(text)));
            }
            if let Some(rest) = self.rest.strip_prefix("<?") {
                let end = rest.find("?>").ok_or(Malformed)?;
                let body = &rest[..end];
                self.rest = &rest[end + 2..];
                let target = body.split([' ', '\t', '\r', '\n']).next().unwrap_or_default().to_owned();
                if target.is_empty() {
                    return Err(Malformed);
                }
                if target == "xml" {
                    // The version must be 1.0 and the encoding one Go reads: go-mssqldb gave decoded text.
                    let content = &body[3..];
                    if let Some(version) = pseudo_attribute(content, "version")
                        && version != "1.0"
                    {
                        return Err(Malformed);
                    }
                    if let Some(encoding) = pseudo_attribute(content, "encoding")
                        && !encoding.eq_ignore_ascii_case("utf-8")
                        && !encoding.eq_ignore_ascii_case("utf-16")
                        && !encoding.eq_ignore_ascii_case("utf-16le")
                    {
                        return Err(Malformed);
                    }
                }
                return Ok(Some(Token::Declaration { target }));
            }
            if let Some(rest) = self.rest.strip_prefix("<!--") {
                let end = rest.find("-->").ok_or(Malformed)?;
                self.rest = &rest[end + 3..];
                return Ok(Some(Token::Comment));
            }
            if let Some(rest) = self.rest.strip_prefix("<![CDATA[") {
                let end = rest.find("]]>").ok_or(Malformed)?;
                let text = rest[..end].to_owned();
                self.rest = &rest[end + 3..];
                return Ok(Some(Token::Text(text)));
            }
            if self.rest.starts_with("<!") {
                return Ok(Some(Token::Directive));
            }
            if let Some(rest) = self.rest.strip_prefix("</") {
                self.rest = rest;
                let name = self.name()?;
                self.space();
                self.rest = self.rest.strip_prefix('>').ok_or(Malformed)?;
                if self.stack.last().map(|(open, _)| open.as_str()) != Some(name.as_str()) {
                    return Err(Malformed);
                }
                self.close();
                return Ok(Some(Token::End));
            }
            self.rest = &self.rest[1..];
            let name = self.name()?;
            let mut raw = Vec::new();
            loop {
                let before = self.rest.len();
                self.space();
                if let Some(rest) = self.rest.strip_prefix("/>") {
                    self.rest = rest;
                    self.pending_end = true;
                    break;
                }
                if let Some(rest) = self.rest.strip_prefix('>') {
                    self.rest = rest;
                    break;
                }
                if self.rest.len() == before {
                    return Err(Malformed);
                }
                let key = self.name()?;
                self.space();
                self.rest = self.rest.strip_prefix('=').ok_or(Malformed)?;
                self.space();
                let quote = self.rest.chars().next().filter(|char| *char == '"' || *char == '\'').ok_or(Malformed)?;
                let body = &self.rest[1..];
                let end = body.find(quote).ok_or(Malformed)?;
                if body[..end].contains('<') {
                    return Err(Malformed);
                }
                let value = unescape(&body[..end])?;
                self.rest = &body[end + 1..];
                raw.push((key, value));
            }
            let mut bindings = Vec::new();
            for (key, value) in &raw {
                let (prefix, local) = Self::split(key);
                if key == "xmlns" {
                    bindings.push((String::new(), value.clone()));
                } else if prefix == "xmlns" {
                    bindings.push((local.to_owned(), value.clone()));
                }
            }
            let undo = bindings.len();
            self.namespaces.extend(bindings);
            let (prefix, local) = Self::split(&name);
            let space = match self.lookup(prefix) {
                Some(url) => url,
                None => prefix.to_owned(),
            };
            let attributes = raw
                .iter()
                .map(|(key, value)| {
                    let (prefix, local) = Self::split(key);
                    let space =
                        if prefix.is_empty() || prefix == "xmlns" { prefix.to_owned() } else { self.lookup(prefix).unwrap_or_else(|| prefix.to_owned()) };
                    (space, local.to_owned(), value.clone())
                })
                .collect();
            self.stack.push((name.clone(), undo));
            self.started = true;
            Ok(Some(Token::Start { space, local: local.to_owned(), attributes }))
        }

        fn close(&mut self) {
            if let Some((_, undo)) = self.stack.pop() {
                self.namespaces.truncate(self.namespaces.len() - undo);
            }
        }
    }

    fn pseudo_attribute<'b>(content: &'b str, name: &str) -> Option<&'b str> {
        let start = content.find(name)? + name.len();
        let rest = content[start..].trim_start().strip_prefix('=')?.trim_start();
        let quote = rest.chars().next().filter(|char| *char == '"' || *char == '\'')?;
        let rest = &rest[1..];
        Some(&rest[..rest.find(quote)?])
    }

    /// Text with its entity and character references replaced.
    fn unescape(text: &str) -> Result<String, Malformed> {
        if !text.contains('&') {
            return Ok(text.replace("\r\n", "\n").replace('\r', "\n"));
        }
        let mut out = String::with_capacity(text.len());
        let mut rest = text;
        while let Some(index) = rest.find('&') {
            out.push_str(&rest[..index]);
            let after = &rest[index + 1..];
            let end = after.find(';').ok_or(Malformed)?;
            let entity = &after[..end];
            let char = match entity {
                "lt" => '<',
                "gt" => '>',
                "amp" => '&',
                "apos" => '\'',
                "quot" => '"',
                _ => {
                    let number = if let Some(hex) = entity.strip_prefix("#x") {
                        u32::from_str_radix(hex, 16).ok()
                    } else if let Some(decimal) = entity.strip_prefix('#') {
                        decimal.parse().ok()
                    } else {
                        None
                    };
                    number.and_then(char::from_u32).ok_or(Malformed)?
                }
            };
            out.push(char);
            rest = &after[end + 1..];
        }
        out.push_str(rest);
        Ok(out.replace("\r\n", "\n").replace('\r', "\n"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn column(name: &str, type_id: i64) -> ColumnInfo {
        ColumnInfo {
            name: name.into(),
            type_id,
            precision: if type_id == 106 { 10 } else { 0 },
            scale: if type_id == 106 { 2 } else { 0 },
            key: 0,
            readable: true,
        }
    }

    #[test]
    fn selects_parse_and_rebuild_as_the_go_driver_does() {
        let columns = [column("id", 56), column("name", 231), column("amount", 106), column("seen", 42), column("notes", 99), column("shape", 240)];
        let built = |sql: &str| build(&parse(sql).unwrap(), &columns).map(|built| (built.statement, built.arguments));
        assert_eq!(
            built("select top 5 id, name from dbo.items where id > 3 and name like N'a%' order by name desc").unwrap(),
            (
                "SELECT TOP (@cy_top) [id],SUBSTRING([name],1,193) AS [name] FROM [dbo].[items] AS [cy_src] WHERE [cy_src].[id] > @term0 AND [cy_src].[name] LIKE @term1 ORDER BY [cy_src].[name] DESC OPTION (EXPAND VIEWS)".to_owned(),
                vec![("term0".into(), Arg::Int(3)), ("term1".into(), Arg::Text("a%".into())), ("cy_top".into(), Arg::Int(5))]
            )
        );
        assert_eq!(
            built("SELECT i.* FROM dbo.items AS i WHERE (i.amount BETWEEN 1.5 AND NULL OR i.id IN (1, NULL)) AND i.seen >= '2024-02-29T10:00:00.5'")
                .map(|built| built.0),
            Err(Unsupported),
            "a star needs every column projectable"
        );
        let projectable = &columns[..5];
        let statement = build(
            &parse("SELECT i.* FROM dbo.items AS i WHERE (i.amount BETWEEN 1.5 AND NULL OR i.id IN (1, NULL)) AND i.seen >= '2024-02-29T10:00:00.5'").unwrap(),
            projectable,
        )
        .unwrap()
        .statement;
        assert_eq!(
            statement,
            "SELECT TOP (201) [id],SUBSTRING([name],1,193) AS [name],[amount],[seen],SUBSTRING([notes],1,193) AS [notes] FROM [dbo].[items] AS [cy_src] WHERE ([cy_src].[amount] BETWEEN CONVERT(decimal(10,2),@term0_0) AND CONVERT(decimal(10,2),NULL) OR [cy_src].[id] IN (@term1_0,NULL)) AND [cy_src].[seen] >= CONVERT(datetime2(7),@term2,126) OPTION (EXPAND VIEWS)"
        );
        assert_eq!(
            build(&parse("SELECT name, COUNT(*) AS n FROM dbo.items GROUP BY name ORDER BY n DESC OFFSET 10 ROWS FETCH NEXT 5 ROWS ONLY").unwrap(), &columns)
                .unwrap()
                .statement,
            "SELECT SUBSTRING([cy_value0],1,193) AS [name],[cy_value1] AS [n] FROM (SELECT [cy_src].[name] AS [cy_value0],COUNT(*) AS [cy_value1] FROM [dbo].[items] AS [cy_src] GROUP BY [cy_src].[name]) AS [cy_src] ORDER BY [cy_src].[cy_value1] DESC,[cy_src].[cy_value0] ASC OFFSET @cy_offset ROWS FETCH NEXT @cy_fetch ROWS ONLY OPTION (EXPAND VIEWS)"
        );
        for refused in [
            "SELECT id FROM dbo.items WHERE notes = 'x'",
            "SELECT id FROM dbo.items ORDER BY notes",
            "SELECT id FROM #temp.items",
            "SELECT id FROM dbo.items; DROP TABLE x",
            "SELECT a.id FROM dbo.items AS b",
            "SELECT id FROM dbo.items WHERE id > 'abc'",
            "SELECT TOP 100001 id FROM dbo.items",
            "SELECT COUNT(*) FROM dbo.items ORDER BY id",
            "SELECT id FROM dbo.items WHERE seen = '2023-02-29'",
        ] {
            assert!(parse(refused).and_then(|plan| build(&plan, &columns)).is_err(), "{refused}");
        }
    }

    #[test]
    fn parameters_are_required_then_bound() {
        let Prepared::Required(names) = prepare("SELECT id FROM dbo.items WHERE id = {{key}} OR id IN ({{key}}, {{other}})", None).unwrap() else { panic!() };
        assert_eq!(names, ["key", "other"]);
        let values: BTreeMap<String, crate::parameters::Parameter> =
            serde_json::from_str(r#"{"key":{"kind":"integer","text":"4"},"other":{"kind":"null"}}"#).unwrap();
        let Prepared::Ready(plan) = prepare("SELECT id FROM dbo.items WHERE id = {{key}} OR id IN ({{key}}, {{other}})", Some(&values)).unwrap() else {
            panic!()
        };
        assert_eq!(plan.filters[1].value, Some(FilterValue::List(vec![Operand::Int(4), Operand::Null])));
        assert!(prepare("SELECT id FROM dbo.items", Some(&values)).is_err());
    }

    #[test]
    fn showplan_batches_write_constants() {
        let batch = showplan_batch(
            "SELECT TOP (@cy_top) [a]]b] FROM [dbo].[t] AS [cy_src] WHERE [cy_src].[a]]b] = @term0 AND [cy_src].[x] < @term1 OPTION (EXPAND VIEWS)",
            &[("term0".into(), Arg::Text("hé".into())), ("term1".into(), Arg::Real(1.1)), ("cy_top".into(), Arg::Int(5))],
        )
        .unwrap();
        assert_eq!(
            batch,
            "SELECT TOP (5) [a]]b] FROM [dbo].[t] AS [cy_src] WHERE [cy_src].[a]]b] = CONVERT(nvarchar(2),0x6800e900) AND [cy_src].[x] < CONVERT(real,1.100000023841858e+00) OPTION (EXPAND VIEWS)"
        );
        assert_eq!(exponent(1e300).unwrap(), "1e+300");
        assert_eq!(exponent(-2.5e-7).unwrap(), "-2.5e-07");
    }

    #[test]
    fn showplans_summarize_their_operators() {
        let document = r#"<?xml version="1.0" encoding="utf-16"?><ShowPlanXML xmlns="http://schemas.microsoft.com/sqlserver/2004/07/showplan" Version="1.6"><BatchSequence><Batch><Statements><StmtSimple StatementType="SELECT"><QueryPlan><RelOp NodeId="0" PhysicalOp="Top" LogicalOp="Top" EstimateRows="5" EstimatedTotalSubtreeCost="0.0032"><Top><RelOp NodeId="1" PhysicalOp="Clustered Index Scan" LogicalOp="Clustered Index Scan" EstimateRows="5" EstimatedTotalSubtreeCost="0.003"/></Top></RelOp></QueryPlan></StmtSimple></Statements></Batch></BatchSequence></ShowPlanXML>"#;
        let grid = summarize_showplan(document).unwrap();
        assert_eq!(grid.rows.len(), 2);
        assert_eq!(grid.rows[1][1].text, "0");
        assert_eq!(grid.rows[0][1].kind, "null");
        assert!(summarize_showplan(&document.replace("SELECT", "INSERT")).is_err());
        assert!(summarize_showplan(&document.replace("<Top>", "<!DOCTYPE x><Top>")).is_err());
    }
}
