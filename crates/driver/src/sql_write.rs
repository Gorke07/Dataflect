//! `native-sql-write-review` and `native-sql-write-apply` for PostgreSQL (`native_sql_write*.go`): one INSERT,
//! UPDATE or DELETE on a single table in a small grammar, reviewed as the rows it matches and applied only while those
//! rows, the table and the statement are unchanged.

use std::cell::Cell as Flag;
use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::browse::Object;
use crate::changes::Column;
use crate::data::{DataColumn, DataIssue};
use crate::import_values::{self, Bound, Raw};
use crate::issue::Issue;
use crate::parameters::Parameter;
use crate::postgres::{self, Failure, Interrupts};
use crate::source::Source;

/// The longest statement (`nativeSQLWriteSQLBytes`).
const MAX_SQL_BYTES: usize = 128 << 10;
/// The most fields a statement names (`nativeSQLWriteMaxFields`).
const MAX_FIELDS: usize = 50;
/// The most rows a statement may change (`nativeSQLWriteRows`).
pub(crate) const MAX_ROWS: usize = 50;
/// The operation budget (`operationTimeout`).
pub(crate) const BUDGET: std::time::Duration = std::time::Duration::from_secs(30);
/// The longest table identity (`catalogByteLimit`).
pub(crate) const IDENTITY_LIMIT: usize = 2 * 1024 * 1024;

/// The review data of a request (`nativeSQLWriteRequest`).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    #[serde(default)]
    pub(crate) environment: String,
    #[serde(default)]
    pub(crate) digest: Option<String>,
}

/// What a review or apply did (`nativeSQLWriteReceipt`).
#[derive(Debug, Serialize)]
pub struct Receipt {
    pub(crate) action: &'static str,
    pub(crate) object: Object,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) digest: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) matched_rows: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) rows: Option<usize>,
}

/// Why a review or apply stopped (`nativeDataIssue`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    InvalidRequest,
    Limit,
    UnsupportedSql,
    InvalidParameters,
    TargetUnavailable,
    UnsupportedTarget,
    Conflict,
    Cancelled,
    CommitUnconfirmed,
    Failed,
    /// The managed write policy refused it.
    Denied,
}

impl Stop {
    pub fn code(self) -> &'static str {
        match self {
            Self::InvalidRequest => "invalid_request",
            Self::Limit => "limit",
            Self::UnsupportedSql => "unsupported_sql",
            Self::InvalidParameters => "invalid_parameters",
            Self::TargetUnavailable => "target_unavailable",
            Self::UnsupportedTarget => "unsupported_target",
            Self::Conflict => "conflict",
            Self::Cancelled => "cancelled",
            Self::CommitUnconfirmed => "commit_unconfirmed",
            Self::Failed => "failed",
            Self::Denied => "denied",
        }
    }
}

impl Serialize for Stop {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut issue = serializer.serialize_struct("nativeDataIssue", 1)?;
        issue.serialize_field("code", self.code())?;
        issue.end()
    }
}

impl From<Issue> for Stop {
    /// A connection that could not be made, or the budget or SIGTERM ending the work.
    fn from(issue: Issue) -> Self {
        match issue {
            Issue::Timeout | Issue::Cancelled => Self::Cancelled,
            _ => Self::TargetUnavailable,
        }
    }
}

impl Failure for Stop {
    fn interrupted(&self) -> bool {
        *self == Self::Cancelled
    }
}

/// The answer to a review or apply.
pub enum Outcome {
    Receipt(Receipt),
    /// The parameter names the review needs values for.
    Required(Vec<String>),
    Stopped(Stop),
}

/// A value in the statement.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Literal {
    Value(Raw),
    /// A `{{name}}` before binding.
    Parameter(String),
    /// A parameter's value after binding.
    Bound(Raw),
}

/// One `name = value` or `name IS [NOT] NULL` (`nativeSQLWriteField`).
#[derive(Debug, Clone)]
pub(crate) struct Field {
    pub(crate) name: String,
    pub(crate) op: &'static str,
    pub(crate) raw: Literal,
}

/// A parsed statement (`nativeSQLWriteStatement`).
#[derive(Debug)]
pub(crate) struct Statement {
    pub(crate) action: &'static str,
    pub(crate) object: Object,
    pub(crate) assignments: Vec<Field>,
    pub(crate) predicates: Vec<Field>,
}

/// The SQL a statement is written in: how names are quoted and folded, and which literal forms exist.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Dialect {
    Postgres,
    Mysql,
    /// T-SQL: `[name]` quoting and `N'...'` text.
    SqlServer,
}

impl Dialect {
    pub(crate) fn of(engine: &str) -> Self {
        match engine {
            "mysql" => Self::Mysql,
            "sqlserver" => Self::SqlServer,
            _ => Self::Postgres,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Token {
    /// A quoted identifier.
    Identifier(String),
    Text(String),
    Parameter(String),
    Word(String),
    Number(String),
    Punctuation(u8),
    /// The `X` of a MySQL `X'...'` hex literal.
    HexPrefix,
}

/// `tokenizeNativeSQLWrite`.
fn tokenize(sql: &str, dialect: Dialect) -> Option<Vec<Token>> {
    let mysql = dialect == Dialect::Mysql;
    if sql.is_empty() || sql.len() > MAX_SQL_BYTES || sql.chars().any(|char| char < ' ' && !matches!(char, '\t' | '\r' | '\n') || char == '\u{7f}') {
        return None;
    }
    let text = sql.as_bytes();
    let mut tokens = Vec::with_capacity(32);
    let letter = |byte: u8| byte == b'_' || byte.is_ascii_alphabetic();
    let identifier_quote = if mysql { b'`' } else { b'"' };
    let mut index = 0;
    while index < text.len() {
        if tokens.len() == MAX_FIELDS * 8 + 20 {
            return None;
        }
        let (start, char) = (index, text[index]);
        match char {
            b' ' | b'\t' | b'\n' | b'\r' => index += 1,
            // A T-SQL `[name]`, where `]]` is a `]`.
            b'[' if dialect == Dialect::SqlServer => {
                index += 1;
                let mut decoded = Vec::new();
                loop {
                    match (text.get(index), text.get(index + 1)) {
                        (None, _) => return None,
                        (Some(b']'), Some(b']')) => {
                            decoded.push(b']');
                            index += 2;
                        }
                        (Some(b']'), _) => break,
                        (Some(&byte), _) => {
                            decoded.push(byte);
                            index += 1;
                        }
                    }
                }
                index += 1;
                tokens.push(Token::Identifier(String::from_utf8(decoded).ok()?));
            }
            _ if char == identifier_quote && dialect != Dialect::SqlServer || char == b'\'' => {
                index += 1;
                let mut decoded = Vec::new();
                loop {
                    if index == text.len() {
                        return None;
                    }
                    // The two MySQL string-escape modes can disagree.
                    if mysql && char == b'\'' && text[index] == b'\\' {
                        return None;
                    }
                    if text[index] != char {
                        decoded.push(text[index]);
                        index += 1;
                    } else if text.get(index + 1) == Some(&char) {
                        decoded.push(char);
                        index += 2;
                    } else {
                        break;
                    }
                }
                index += 1;
                let decoded = String::from_utf8(decoded).ok()?;
                tokens.push(if char == b'\'' { Token::Text(decoded) } else { Token::Identifier(decoded) });
            }
            _ if text[index..].starts_with(b"{{") => {
                let site = crate::parameters::site(sql, index)?;
                index = site.end;
                tokens.push(Token::Parameter(site.name));
            }
            _ if letter(char) => {
                index += 1;
                while index < text.len() && (letter(text[index]) || text[index].is_ascii_digit()) {
                    index += 1;
                }
                if mysql && index == start + 1 && matches!(char, b'X' | b'x') && text.get(index) == Some(&b'\'') {
                    tokens.push(Token::HexPrefix);
                } else if dialect == Dialect::SqlServer && index == start + 1 && matches!(char, b'N' | b'n') && text.get(index) == Some(&b'\'') {
                    // `N'...'` is Unicode text, which every SQL Server text value is bound as.
                } else {
                    tokens.push(Token::Word(sql[start..index].to_owned()));
                }
            }
            b'0'..=b'9' | b'-' | b'+' => {
                index += 1;
                while index < text.len() && b"0123456789eE.+-".contains(&text[index]) {
                    index += 1;
                }
                if index < text.len() && (letter(text[index]) || text[index] >= 0x80) {
                    return None;
                }
                let number = sql[start..index].strip_prefix('+').unwrap_or(&sql[start..index]);
                if number.is_empty() || !crate::data::json_number(number) {
                    return None;
                }
                tokens.push(Token::Number(number.to_owned()));
            }
            b'=' | b',' | b'(' | b')' | b'.' | b';' => {
                index += 1;
                tokens.push(Token::Punctuation(char));
            }
            _ => return None,
        }
    }
    Some(tokens)
}

/// `nativeSQLWriteParser`.
struct Parser {
    tokens: std::collections::VecDeque<Token>,
    /// Whether a bare name keeps its case, as MySQL and SQL Server keep it.
    keep_case: bool,
}

impl Parser {
    fn word(&mut self, upper: &str) -> bool {
        if matches!(self.tokens.front(), Some(Token::Word(word)) if word.eq_ignore_ascii_case(upper)) {
            self.tokens.pop_front();
            return true;
        }
        false
    }

    fn take(&mut self, punctuation: u8) -> bool {
        if self.tokens.front() == Some(&Token::Punctuation(punctuation)) {
            self.tokens.pop_front();
            return true;
        }
        false
    }

    fn identifier(&mut self) -> Option<String> {
        let name = match self.tokens.front()? {
            Token::Identifier(name) => name.clone(),
            Token::Word(word) => {
                // PostgreSQL folds a bare name to lower case; MySQL and SQL Server keep it.
                let name = if self.keep_case { word.clone() } else { word.to_lowercase() };
                // Bare names whose reading in this grammar could be ambiguous.
                if matches!(
                    word.to_uppercase().as_str(),
                    "NULL"
                        | "TRUE"
                        | "FALSE"
                        | "DEFAULT"
                        | "AND"
                        | "OR"
                        | "WHERE"
                        | "VALUES"
                        | "SET"
                        | "ONLY"
                        | "SELECT"
                        | "INSERT"
                        | "UPDATE"
                        | "DELETE"
                        | "FROM"
                        | "INTO"
                        | "AS"
                        | "IS"
                        | "NOT"
                        | "RETURNING"
                        | "ON"
                        | "CONFLICT"
                        | "LIMIT"
                        | "ORDER"
                        | "GROUP"
                        | "JOIN"
                        | "WITH"
                ) {
                    return None;
                }
                name
            }
            _ => return None,
        };
        self.tokens.pop_front();
        crate::browse::valid_column(&name).then_some(name)
    }

    fn literal(&mut self) -> Option<Literal> {
        let literal = match self.tokens.front()? {
            Token::Text(text) => Literal::Value(Raw::Text(text.clone())),
            Token::Parameter(name) => Literal::Parameter(name.clone()),
            Token::Number(number) => Literal::Value(Raw::Number(number.clone())),
            Token::HexPrefix => {
                self.tokens.pop_front();
                let Some(Token::Text(digits)) = self.tokens.pop_front() else { return None };
                return decode_hex(&digits).map(|bytes| Literal::Value(Raw::Bytes(bytes)));
            }
            Token::Word(_) => {
                return if self.word("NULL") {
                    Some(Literal::Value(Raw::Null))
                } else if self.word("TRUE") {
                    Some(Literal::Value(Raw::Bool(true)))
                } else if self.word("FALSE") {
                    Some(Literal::Value(Raw::Bool(false)))
                } else {
                    None
                };
            }
            _ => return None,
        };
        self.tokens.pop_front();
        Some(literal)
    }

    fn insertion(&mut self) -> Option<Vec<Field>> {
        if !self.take(b'(') {
            return None;
        }
        let mut fields: Vec<Field> = Vec::new();
        loop {
            let name = self.identifier()?;
            if fields.iter().any(|field| field.name == name) || fields.len() == MAX_FIELDS {
                return None;
            }
            fields.push(Field { name, op: "", raw: Literal::Value(Raw::Null) });
            if !self.take(b',') {
                break;
            }
        }
        if !self.take(b')') || !self.word("VALUES") || !self.take(b'(') {
            return None;
        }
        for (index, field) in fields.iter_mut().enumerate() {
            if index > 0 && !self.take(b',') {
                return None;
            }
            field.raw = self.literal()?;
        }
        self.take(b')').then_some(fields)
    }

    fn fields(&mut self, predicate: bool) -> Option<Vec<Field>> {
        let mut fields: Vec<Field> = Vec::new();
        loop {
            let name = self.identifier()?;
            if fields.iter().any(|field| field.name == name) || fields.len() == MAX_FIELDS {
                return None;
            }
            let mut field = Field { name, op: "=", raw: Literal::Value(Raw::Null) };
            if predicate && self.word("IS") {
                field.op = if self.word("NOT") { "IS NOT NULL" } else { "IS NULL" };
                if !self.word("NULL") {
                    return None;
                }
            } else {
                if !self.take(b'=') {
                    return None;
                }
                field.raw = self.literal()?;
                if predicate && field.raw == Literal::Value(Raw::Null) {
                    return None;
                }
            }
            fields.push(field);
            let more = if predicate { self.word("AND") } else { self.take(b',') };
            if !more {
                return Some(fields);
            }
        }
    }
}

/// `parseNativeSQLWrite`.
pub(crate) fn parse(sql: &str, dialect: Dialect) -> Option<Statement> {
    let mut parser = Parser { tokens: tokenize(sql, dialect)?.into(), keep_case: dialect != Dialect::Postgres };
    let action = if parser.word("INSERT") {
        if !parser.word("INTO") {
            return None;
        }
        "insert"
    } else if parser.word("UPDATE") {
        "update"
    } else if parser.word("DELETE") && parser.word("FROM") {
        "delete"
    } else {
        return None;
    };
    let schema = parser.identifier()?;
    if !parser.take(b'.') {
        return None;
    }
    let name = parser.identifier()?;
    let mut statement = Statement { action, object: Object { schema, name, kind: "table".into() }, assignments: Vec::new(), predicates: Vec::new() };
    match action {
        "insert" => statement.assignments = parser.insertion()?,
        "update" => {
            if !parser.word("SET") {
                return None;
            }
            statement.assignments = parser.fields(false)?;
        }
        _ => {}
    }
    if action != "insert" {
        if !parser.word("WHERE") {
            return None;
        }
        statement.predicates = parser.fields(true)?;
    }
    parser.take(b';');
    parser.tokens.is_empty().then_some(statement)
}

impl Statement {
    /// `parameterNames`: each name once, in the order of first use.
    fn parameter_names(&self) -> Vec<String> {
        let mut names: Vec<String> = Vec::new();
        for field in self.assignments.iter().chain(&self.predicates) {
            if let Literal::Parameter(name) = &field.raw
                && !names.contains(name)
            {
                names.push(name.clone());
            }
        }
        names
    }

    /// `bindParameters`: every name has a value and no value is left over.
    fn bind(&mut self, names: &[String], values: Option<&BTreeMap<String, Parameter>>) -> bool {
        let count = values.map_or(0, BTreeMap::len);
        if names.len() != count {
            return false;
        }
        let Some(values) = values else { return true };
        let mut bound = std::collections::HashMap::new();
        let mut total = 0;
        for name in names {
            let parameter = values.get(name);
            total += parameter.and_then(|parameter| parameter.text.as_deref()).map_or(0, str::len);
            let Some(parameter) = parameter.filter(|_| total <= 48 * 1024) else { return false };
            let Some(value) = parameter_value(parameter) else { return false };
            bound.insert(name.clone(), value);
        }
        for (fields, predicate) in [(&mut self.assignments, false), (&mut self.predicates, true)] {
            for field in fields.iter_mut() {
                if let Literal::Parameter(name) = &field.raw {
                    let value = bound[name].clone();
                    // Equality with NULL stays outside the grammar.
                    if predicate && value == Raw::Null {
                        return false;
                    }
                    field.raw = Literal::Bound(value);
                }
            }
        }
        true
    }
}

/// `parseQueryParameter`, with numbers kept as their exact decimal text as SQL write literals are.
fn parameter_value(parameter: &Parameter) -> Option<Raw> {
    let text = parameter.text.as_deref().unwrap_or_default();
    if text.len() > 4096 || text.contains('\0') {
        return None;
    }
    match parameter.kind.as_deref().unwrap_or_default() {
        "text" => Some(Raw::Text(text.to_owned())),
        "null" if text.is_empty() => Some(Raw::Null),
        "integer" => text.parse::<i64>().ok().map(|number| Raw::Number(number.to_string())),
        "real" => crate::parameters::finite_number(text).map(|_| Raw::Number(real_number(text))),
        "boolean" if text == "true" => Some(Raw::Bool(true)),
        "boolean" if text == "false" => Some(Raw::Bool(false)),
        _ => None,
    }
}

/// `nativeSQLWriteRealNumber`: forms such as `+.5` and `001.` as JSON numbers of the same value.
fn real_number(input: &str) -> String {
    let (input, negative) = match input.strip_prefix('-') {
        Some(rest) => (rest, true),
        None => (input, false),
    };
    let input = input.strip_prefix('+').unwrap_or(input);
    let (input, exponent) = match input.find(['e', 'E']) {
        Some(at) => input.split_at(at),
        None => (input, ""),
    };
    let (whole, fraction) = input.split_once('.').unwrap_or((input, ""));
    let mut whole = whole.trim_start_matches('0').to_owned();
    if whole.is_empty() {
        whole = "0".into();
    }
    if negative {
        whole.insert(0, '-');
    }
    if !fraction.is_empty() {
        whole = format!("{whole}.{fraction}");
    }
    whole + exponent
}

/// A statement ready to run (`compiledNativeSQLWrite`).
pub(crate) struct Compiled {
    pub(crate) statement: String,
    pub(crate) args: Vec<Bound>,
    pub(crate) filter: String,
    pub(crate) predicate_args: Vec<Bound>,
}

/// `nativeSQLWritePlaceholder`.
fn placeholder(field: &Column, index: usize, mysql: bool) -> String {
    if mysql {
        return "?".into();
    }
    format!("CAST(${index}::text AS {})", field.ComparisonType)
}

/// `nativeSQLWriteArg`: what is sent for a literal or bound value.
fn argument(field: &Column, raw: &Literal, mysql: bool) -> Result<Bound, Stop> {
    let (raw, issue) = match raw {
        Literal::Value(raw) => (raw.clone(), Stop::UnsupportedSql),
        Literal::Bound(raw) => (raw.clone(), Stop::InvalidParameters),
        Literal::Parameter(_) => return Err(Stop::InvalidParameters),
    };
    let raw = match raw {
        Raw::Text(text) if !mysql && import_values::base_type(field) == "BYTEA" => {
            let digits = text.strip_prefix("\\x").ok_or(issue)?;
            Raw::Bytes(decode_hex(digits).ok_or(issue)?)
        }
        raw => raw,
    };
    let field = Column {
        Nullable: if field.Nullable.eq_ignore_ascii_case("no") { "No".into() } else { field.Nullable.clone() },
        Name: field.Name.clone(),
        Type: field.Type.clone(),
        Default: crate::changes::NullString { String: field.Default.String.clone(), Valid: field.Default.Valid },
        Primary: field.Primary,
        Generated: field.Generated,
        Identity: field.Identity,
        ComparisonType: field.ComparisonType.clone(),
    };
    import_values::engine_validate(&field, &raw, mysql).map_err(|()| issue)?;
    if mysql {
        return import_values::bind_mysql(&field, &raw).map_err(|()| issue);
    }
    import_values::bind(&field, &raw).map(|text| text.map_or(Bound::Null, Bound::Text)).map_err(|()| issue)
}

/// `hex.DecodeString`: pairs of hex digits in either case, and nothing else.
fn decode_hex(digits: &str) -> Option<Vec<u8>> {
    if !digits.len().is_multiple_of(2) || !digits.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    (0..digits.len()).step_by(2).map(|index| u8::from_str_radix(digits.get(index..index + 2)?, 16).ok()).collect()
}

/// `compileNativeSQLWriteWhere`.
fn compile_where(predicates: &[Field], fields: &[Column], offset: usize, mysql: bool) -> Result<(String, Vec<Bound>), Stop> {
    if predicates.is_empty() {
        return Err(Stop::UnsupportedSql);
    }
    let mut expressions = Vec::with_capacity(predicates.len());
    let mut args = Vec::with_capacity(predicates.len());
    for predicate in predicates {
        let field = fields.iter().find(|field| field.Name == predicate.name).ok_or(Stop::UnsupportedTarget)?;
        if predicate.op == "=" && !import_values::engine_type_supported(field, mysql) {
            return Err(Stop::UnsupportedTarget);
        }
        let name = quote(&field.Name, mysql);
        if predicate.op != "=" {
            expressions.push(format!("{name} {}", predicate.op));
            continue;
        }
        args.push(argument(field, &predicate.raw, mysql)?);
        expressions.push(format!("{name}={}", placeholder(field, offset + args.len(), mysql)));
    }
    Ok((format!(" WHERE {}", expressions.join(" AND ")), args))
}

fn quote(name: &str, mysql: bool) -> String {
    if mysql { crate::mysql::quote(name) } else { crate::data::quote(name) }
}

/// `compileNativeSQLWrite`.
pub(crate) fn compile(statement: &Statement, fields: &[Column], columns: &[DataColumn], primary: &[usize], mysql: bool) -> Result<Compiled, Stop> {
    let mut names = std::collections::HashSet::new();
    if fields.len() != columns.len() || fields.iter().any(|field| !names.insert(field.Name.as_str())) {
        return Err(Stop::UnsupportedTarget);
    }
    let find = |name: &str| fields.iter().find(|field| field.Name == name);
    let mut assigned: Vec<&Field> = Vec::with_capacity(statement.assignments.len());
    let (mut write_names, mut write_params) = (Vec::new(), Vec::new());
    let mut args = Vec::new();
    for assignment in &statement.assignments {
        let field = find(&assignment.name).ok_or(Stop::UnsupportedTarget)?;
        if field.Generated || !import_values::engine_type_supported(field, mysql) || statement.action == "update" && (field.Primary != 0 || field.Identity) {
            return Err(Stop::UnsupportedTarget);
        }
        args.push(argument(field, &assignment.raw, mysql)?);
        write_names.push(quote(&field.Name, mysql));
        write_params.push(placeholder(field, args.len(), mysql));
        assigned.push(assignment);
    }
    let mut predicates = statement.predicates.clone();
    if statement.action == "insert" {
        // Without the whole key, an insert receipt could be replayed against another generated identity.
        for &index in primary {
            let entry = assigned.iter().find(|entry| entry.name == columns[index].name).ok_or(Stop::UnsupportedTarget)?;
            if entry.raw == Literal::Value(Raw::Null) {
                return Err(Stop::UnsupportedTarget);
            }
            predicates.push(Field { op: "=", ..(*entry).clone() });
        }
        if fields.iter().any(|field| !assigned.iter().any(|entry| entry.name == field.Name) && import_values::required(field)) {
            return Err(Stop::UnsupportedTarget);
        }
    }
    let (filter, predicate_args) = compile_where(&predicates, fields, 0, mysql)?;
    let target = if mysql { crate::mysql_catalog::qualified(&statement.object) } else { crate::data::qualified(&statement.object) };
    // PostgreSQL writes ONLY the named table, never its inheritance children.
    let only = if mysql { "" } else { "ONLY " };
    let (statement, args) = match statement.action {
        "insert" => (format!("INSERT INTO {target} ({}) VALUES ({})", write_names.join(","), write_params.join(",")), args),
        "update" => {
            let sets: Vec<String> = write_names.iter().zip(&write_params).map(|(name, param)| format!("{name}={param}")).collect();
            let (filter, more) = compile_where(&predicates, fields, args.len(), mysql)?;
            let mut args = args;
            args.extend(more);
            (format!("UPDATE {only}{target} SET {}{filter}", sets.join(",")), args)
        }
        _ => (format!("DELETE FROM {only}{target}{filter}"), predicate_args.clone()),
    };
    Ok(Compiled { statement, args, filter, predicate_args })
}

/// Checks before any server work: the request, the statement and its parameters.
struct Checked {
    statement: Statement,
}

/// The request checks of `executeNativeSQLWrite`, before connecting. For an apply the managed policy is read first,
/// as the Go driver does before it looks at the request.
fn check(
    apply: bool,
    source: &Source,
    object: Option<&Object>,
    sql: &str,
    parameters: Option<&BTreeMap<String, Parameter>>,
    input: Option<&Input>,
) -> Result<Result<Checked, Vec<String>>, Stop> {
    if apply && source.engine != "sqlserver" {
        let environment = input.map_or("", |input| input.environment.as_str());
        policy_allows(source, environment)?;
    }
    let Some(input) = input else { return Err(Stop::InvalidRequest) };
    let digest = input.digest.as_deref().unwrap_or_default();
    let valid_digest = digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    if source.read_only == apply || !matches!(input.environment.as_str(), "development" | "staging") || if apply { !valid_digest } else { !digest.is_empty() } {
        return Err(Stop::InvalidRequest);
    }
    // A SQL Server write, its review included, is granted only as a row edit is: by an exact rule of a classifying
    // machine policy.
    if source.engine == "sqlserver" && !crate::policy::sqlserver_row_write(source, &input.environment) {
        return Err(Stop::Denied);
    }
    if sql.len() > MAX_SQL_BYTES {
        return Err(Stop::Limit);
    }
    let mut statement = parse(sql, Dialect::of(&source.engine)).ok_or(Stop::UnsupportedSql)?;
    if object.is_some_and(|object| *object != Object::default() && *object != statement.object) {
        return Err(Stop::InvalidRequest);
    }
    let names = statement.parameter_names();
    if names.len() > 24 {
        return Err(Stop::InvalidParameters);
    }
    if !apply && parameters.is_none() && !names.is_empty() {
        return Ok(Err(names));
    }
    if !statement.bind(&names, parameters) {
        return Err(Stop::InvalidParameters);
    }
    Ok(Ok(Checked { statement }))
}

/// `checkDatabaseWritePolicy` for an apply: unreadable policy files, or a policy that does not allow this connection
/// in this environment, deny it.
pub(crate) fn policy_allows(source: &Source, environment: &str) -> Result<bool, Stop> {
    let policy = crate::policy::current().map_err(|_| Stop::Denied)?;
    let ssh = source.ssh_bastion.as_deref().unwrap_or_default();
    if !policy.allows(&source.engine, &source.host, source.port, &source.database, ssh, environment) {
        return Err(Stop::Denied);
    }
    Ok(policy.classified())
}

/// A review or apply.
pub async fn run(
    apply: bool,
    source: &Source,
    object: Option<&Object>,
    sql: Option<&str>,
    parameters: Option<&BTreeMap<String, Parameter>>,
    input: Option<&Input>,
) -> Outcome {
    let checked = match check(apply, source, object, sql.unwrap_or_default(), parameters, input) {
        Ok(Ok(checked)) => checked,
        Ok(Err(names)) => return Outcome::Required(names),
        Err(stop) => return Outcome::Stopped(stop),
    };
    let input = input.expect("checked");
    if source.engine == "mysql" {
        return crate::mysql_sql_write::run(apply, source, sql.unwrap_or_default(), parameters, input, &checked.statement).await;
    }
    if source.engine == "sqlserver" {
        return crate::sqlserver_sql_write::run(apply, source, sql.unwrap_or_default(), parameters, input, &checked.statement).await;
    }
    if postgres::settings(source).is_err() {
        return Outcome::Stopped(Stop::TargetUnavailable);
    }
    // A review is read-only: SIGTERM and the budget cancel its statement. An apply is writable: SIGTERM ends the
    // process unless an SSH hop is in use, and an interrupted statement only loses its connection.
    let ssh = source.ssh_bastion.as_deref().is_some_and(|ssh| !ssh.is_empty());
    let interrupts = if apply { Interrupts { sigterm: ssh, cancel: false } } else { Interrupts { sigterm: true, cancel: true } };
    let committing = Flag::new(false);
    let result = postgres::with_session_interrupts(source, BUDGET, interrupts, async |session| {
        review_or_apply(&session.client, apply, source, sql.unwrap_or_default(), parameters, input, &checked.statement, &committing).await
    })
    .await;
    match result {
        Ok(receipt) => Outcome::Receipt(receipt),
        Err(Stop::Cancelled) if committing.get() => Outcome::Stopped(Stop::CommitUnconfirmed),
        Err(stop) => Outcome::Stopped(stop),
    }
}

fn sqlstate(error: &tokio_postgres::Error) -> Option<&str> {
    error.as_db_error().map(|server| server.code().code())
}

/// `lockNativeImportTarget` for PostgreSQL: lock the table, then read its identity and columns as the import does.
async fn lock_target(client: &tokio_postgres::Client, object: &Object, apply: bool) -> Result<(String, Vec<Column>), Stop> {
    let failed = |error: tokio_postgres::Error| if sqlstate(&error) == Some("42501") { Stop::TargetUnavailable } else { Stop::UnsupportedTarget };
    crate::browse::require_visible(client, object).await.map_err(|_| Stop::UnsupportedTarget)?;
    // DDL and other writers cannot change the reviewed structure while the apply writes.
    let mode = if apply { "SHARE ROW EXCLUSIVE" } else { "ACCESS SHARE" };
    client.batch_execute(&format!("LOCK TABLE ONLY {} IN {mode} MODE", crate::data::qualified(object))).await.map_err(failed)?;
    crate::browse::require_visible(client, object).await.map_err(|_| Stop::UnsupportedTarget)?;
    client.batch_execute(&format!("SET LOCAL search_path TO pg_catalog, {}", crate::data::quote(&object.schema))).await.map_err(failed)?;
    let rows = client.query(TARGET_IDENTITY, &[&object.schema, &object.name]).await.map_err(failed)?;
    let identity: String = rows.first().and_then(|row| row.try_get(0).ok()).ok_or(Stop::UnsupportedTarget)?;
    if identity.len() > IDENTITY_LIMIT {
        return Err(Stop::UnsupportedTarget);
    }
    let fields = crate::changes::columns(client, object).await.map_err(|_| Stop::UnsupportedTarget)?;
    Ok((identity, fields))
}

#[allow(clippy::too_many_arguments)]
async fn review_or_apply(
    client: &tokio_postgres::Client,
    apply: bool,
    source: &Source,
    sql: &str,
    parameters: Option<&BTreeMap<String, Parameter>>,
    input: &Input,
    statement: &Statement,
    committing: &Flag<bool>,
) -> Result<Receipt, Stop> {
    let begin = if apply { "BEGIN ISOLATION LEVEL READ COMMITTED" } else { "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY" };
    client.batch_execute(begin).await.map_err(|_| Stop::TargetUnavailable)?;
    let result = transaction(client, apply, source, sql, parameters, input, statement, committing).await;
    if result.is_err() && !committing.get() {
        let _ = client.batch_execute("ROLLBACK").await;
    }
    result
}

#[allow(clippy::too_many_arguments)]
async fn transaction(
    client: &tokio_postgres::Client,
    apply: bool,
    source: &Source,
    sql: &str,
    parameters: Option<&BTreeMap<String, Parameter>>,
    input: &Input,
    statement: &Statement,
    committing: &Flag<bool>,
) -> Result<Receipt, Stop> {
    let object = &statement.object;
    let (identity, fields) = lock_target(client, object, apply).await?;
    let (catalog, key) = crate::data::inventory(client, object).await.map_err(target_issue)?;
    let (columns, primary) = crate::data::data_columns(&catalog, &key, false).map_err(target_issue)?;
    let layout = crate::data::layout(client, source, object, &columns).await.map_err(|_| Stop::UnsupportedTarget)?;
    let compiled = compile(statement, &fields, &columns, &primary, false)?;
    guard_effects(client, statement, &fields).await?;
    let mut preimages = preimages(client, object, &columns, &primary, &compiled).await?;
    let mut count = preimages.len();
    if statement.action == "insert" {
        if count != 0 {
            return Err(Stop::Conflict);
        }
        count = 1;
    }
    // Matching rows may come in any order.
    preimages.sort();
    let digest = digest(sql, &input.environment, &identity, &layout, &preimages, parameters);
    let mut receipt = Receipt { action: statement.action, object: object.clone(), digest: None, matched_rows: None, rows: None };
    if !apply {
        client.batch_execute("ROLLBACK").await.map_err(|_| Stop::Failed)?;
        receipt.digest = Some(digest);
        receipt.matched_rows = Some(count);
        return Ok(receipt);
    }
    if input.digest.as_deref() != Some(digest.as_str()) {
        return Err(Stop::Conflict);
    }
    policy_allows(source, &input.environment)?;
    let prepared = client.prepare(&compiled.statement).await.map_err(|_| Stop::TargetUnavailable)?;
    let params: Vec<Option<&str>> = compiled.args.iter().map(Bound::text).collect();
    let affected = async {
        let rows = client.query_raw_with_result_formats_nullable(&prepared, &params, &[]).await?;
        let mut rows = std::pin::pin!(rows);
        while let Some(row) = std::future::poll_fn(|context| futures_util::Stream::poll_next(rows.as_mut(), context)).await {
            row?;
        }
        Ok::<_, tokio_postgres::Error>(rows.rows_affected().unwrap_or_default())
    }
    .await
    .map_err(|error| if sqlstate(&error) == Some("42501") { Stop::TargetUnavailable } else { Stop::Conflict })?;
    if affected != count as u64 {
        return Err(Stop::Conflict);
    }
    // `enforceClassifiedDatabaseCommit`: the policy is read once more before the commit.
    policy_allows(source, &input.environment)?;
    committing.set(true);
    match client.batch_execute("COMMIT").await {
        Ok(()) => {
            receipt.rows = Some(count);
            Ok(receipt)
        }
        Err(error) if matches!(sqlstate(&error), Some("40000" | "40001" | "40002" | "40P01")) => {
            committing.set(false);
            Err(Stop::Conflict)
        }
        Err(_) => Err(Stop::CommitUnconfirmed),
    }
}

/// An inventory issue as a write reports it: a limit, or a table it cannot write.
fn target_issue(issue: DataIssue) -> Stop {
    if issue == DataIssue::Limit { Stop::Limit } else { Stop::UnsupportedTarget }
}

/// `guardNativeSQLWriteEffects`: refuse tables where the statement could change more than it names.
async fn guard_effects(client: &tokio_postgres::Client, statement: &Statement, fields: &[Column]) -> Result<(), Stop> {
    let object = &statement.object;
    let unsafe_operators = client.query(UNSAFE_OPERATORS, &[&object.schema, &object.name]).await.map_err(|_| Stop::UnsupportedTarget)?;
    if unsafe_operators.first().and_then(|row| row.try_get::<_, bool>(0).ok()) != Some(false) {
        return Err(Stop::UnsupportedTarget);
    }
    match statement.action {
        "update" => {
            // Generated columns can change without a SET item.
            if fields.iter().any(|field| field.Generated) {
                return Err(Stop::UnsupportedTarget);
            }
            let protected = protected_columns(client, object).await.ok_or(Stop::UnsupportedTarget)?;
            if statement.assignments.iter().any(|assignment| protected.contains(&assignment.name)) {
                return Err(Stop::UnsupportedTarget);
            }
        }
        "delete" if crate::data::mutating_delete_cascades(client, object).await => {
            return Err(Stop::UnsupportedTarget);
        }
        _ => {}
    }
    Ok(())
}

/// `nativeDataProtectedColumns` for PostgreSQL: referenced columns whose change could cascade or reset another table.
pub(crate) async fn protected_columns(client: &tokio_postgres::Client, object: &Object) -> Option<Vec<String>> {
    let rows = client
        .query(
            "SELECT DISTINCT a.attname
			FROM pg_catalog.pg_constraint f
			JOIN pg_catalog.pg_class c ON c.oid=f.confrelid
			JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
			JOIN pg_catalog.pg_attribute a ON a.attrelid=c.oid AND a.attnum=ANY(f.confkey)
			WHERE n.nspname=$1 AND c.relname=$2 AND f.contype='f' AND f.confupdtype NOT IN ('a','r')",
            &[&object.schema, &object.name],
        )
        .await
        .ok()?;
    // Go reads at most 8192 names and refuses the table when it reached that many.
    if rows.len() >= 8192 {
        return None;
    }
    rows.iter().map(|row| row.try_get::<_, Option<String>>(0).ok()).collect::<Option<Vec<_>>>().map(|names| names.into_iter().flatten().collect())
}

/// `readNativeSQLWritePreimages`: the revision of each row the statement matches, at most 50.
async fn preimages(
    client: &tokio_postgres::Client,
    object: &Object,
    columns: &[DataColumn],
    primary: &[usize],
    compiled: &Compiled,
) -> Result<Vec<String>, Stop> {
    let query = format!("{}{} LIMIT {}", crate::data::select(object, columns), compiled.filter, MAX_ROWS + 1);
    let params: Vec<Option<&str>> = compiled.predicate_args.iter().map(Bound::text).collect();
    let mut revisions = Vec::new();
    crate::data::walk(client, &query, &params, columns, primary, &mut |_, row, _| {
        if revisions.len() == MAX_ROWS {
            return Err(DataIssue::Limit);
        }
        revisions.push(row.revision);
        Ok(())
    })
    .await
    .map_err(|issue| if issue == DataIssue::Limit { Stop::Limit } else { Stop::TargetUnavailable })?;
    Ok(revisions)
}

/// `nativeSQLWriteDigest`: version 1 without parameters, version 2 with them.
pub(crate) fn digest(
    sql: &str,
    environment: &str,
    identity: &str,
    layout: &str,
    preimages: &[String],
    parameters: Option<&BTreeMap<String, Parameter>>,
) -> String {
    #[derive(Serialize)]
    struct Value<'a> {
        kind: &'a str,
        #[serde(skip_serializing_if = "str::is_empty")]
        text: &'a str,
    }
    #[derive(Serialize)]
    #[allow(non_snake_case)]
    struct Review<'a> {
        Version: i64,
        SQL: &'a str,
        Environment: &'a str,
        Identity: &'a str,
        Layout: &'a str,
        Preimages: &'a [String],
        #[serde(skip_serializing_if = "Option::is_none")]
        Parameters: Option<BTreeMap<&'a str, Value<'a>>>,
    }
    let parameters = parameters.filter(|parameters| !parameters.is_empty()).map(|parameters| {
        parameters
            .iter()
            .map(|(name, value)| (name.as_str(), Value { kind: value.kind.as_deref().unwrap_or_default(), text: value.text.as_deref().unwrap_or_default() }))
            .collect()
    });
    let review = Review {
        Version: if parameters.is_some() { 2 } else { 1 },
        SQL: sql,
        Environment: environment,
        Identity: identity,
        Layout: layout,
        Preimages: preimages,
        Parameters: parameters,
    };
    let encoded = crate::json::go_encode(&review).unwrap_or_default();
    Sha256::digest(encoded.as_bytes()).iter().map(|byte| format!("{byte:02x}")).collect()
}

/// `postgresNativeImportIdentity`: the table and everything about it a reviewed write depends on.
pub(crate) const TARGET_IDENTITY: &str = r#"SELECT pg_catalog.jsonb_build_array(
	c.oid, pg_catalog.current_database(), c.reltype, c.relpersistence, c.reloptions, c.reltablespace, c.relreplident,
	pg_catalog.current_setting('TimeZone'), pg_catalog.current_setting('DateStyle'),
	pg_catalog.current_setting('server_encoding'),
	(SELECT pg_catalog.jsonb_agg(pg_catalog.jsonb_build_array(a.attnum,a.attname,a.atttypid,
		a.atttypmod,a.attcollation,a.attidentity,a.attgenerated,a.attnotnull,a.attstorage,
		pg_catalog.to_jsonb(a)->>'attcompression',a.attacl) ORDER BY a.attnum)
		FROM pg_catalog.pg_attribute a WHERE a.attrelid=c.oid AND a.attnum>0 AND NOT a.attisdropped),
	(SELECT pg_catalog.jsonb_agg(pg_catalog.jsonb_build_array(cn.conname,
		pg_catalog.pg_get_constraintdef(cn.oid,false),cn.condeferrable,cn.condeferred,cn.convalidated) ORDER BY cn.conname)
		FROM pg_catalog.pg_constraint cn WHERE cn.conrelid=c.oid),
	(SELECT pg_catalog.jsonb_agg(pg_catalog.jsonb_build_array(i.indexrelid,
		pg_catalog.pg_get_indexdef(i.indexrelid),i.indisvalid,i.indisready) ORDER BY i.indexrelid)
		FROM pg_catalog.pg_index i WHERE i.indrelid=c.oid)
	)::text
	FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
	JOIN pg_catalog.pg_am am ON am.oid=c.relam
	WHERE n.nspname::text COLLATE "C"=$1 AND c.relname::text COLLATE "C"=$2
		AND c.relkind='r' AND c.relpersistence='p' AND am.amname='heap' AND NOT c.relispartition AND c.reloftype=0
		AND NOT c.relrowsecurity AND NOT c.relforcerowsecurity
		AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_inherits i WHERE i.inhrelid=c.oid OR i.inhparent=c.oid)
		AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_trigger t WHERE t.tgrelid=c.oid AND NOT t.tgisinternal)
		AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_rewrite r WHERE r.ev_class=c.oid)
		AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_policy p WHERE p.polrelid=c.oid)
		AND NOT EXISTS (
			SELECT 1 FROM pg_catalog.pg_depend dep
			JOIN pg_catalog.pg_proc proc ON dep.refclassid='pg_catalog.pg_proc'::regclass AND proc.oid=dep.refobjid
			WHERE (
				dep.classid='pg_catalog.pg_attrdef'::regclass AND dep.objid IN (
					SELECT d.oid FROM pg_catalog.pg_attrdef d WHERE d.adrelid=c.oid)
				OR dep.classid='pg_catalog.pg_constraint'::regclass AND dep.objid IN (
					SELECT cn.oid FROM pg_catalog.pg_constraint cn WHERE cn.conrelid=c.oid)
				OR dep.classid='pg_catalog.pg_class'::regclass AND dep.objid IN (
					SELECT i.indexrelid FROM pg_catalog.pg_index i WHERE i.indrelid=c.oid)
			)
		)"#;

/// Custom operators behind the table's indexes and constraints (`postgresNativeSQLWriteUnsafeOperators`).
pub(crate) const UNSAFE_OPERATORS: &str = r#"WITH target AS (
	SELECT c.oid FROM pg_catalog.pg_class c
	JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
	WHERE n.nspname=$1 AND c.relname=$2
)
SELECT EXISTS (
	SELECT 1 FROM target t
	JOIN pg_catalog.pg_index i ON i.indrelid=t.oid
	CROSS JOIN LATERAL pg_catalog.unnest(i.indclass) k(opclass)
	JOIN pg_catalog.pg_opclass cl ON cl.oid=k.opclass
	JOIN pg_catalog.pg_namespace n ON n.oid=cl.opcnamespace
	WHERE n.nspname<>'pg_catalog'
) OR EXISTS (
	SELECT 1 FROM target t
	JOIN pg_catalog.pg_constraint cn ON cn.conrelid=t.oid OR cn.confrelid=t.oid
	CROSS JOIN LATERAL pg_catalog.unnest(cn.conpfeqop || cn.conppeqop || cn.conffeqop || cn.conexclop) o(operator)
	JOIN pg_catalog.pg_operator op ON op.oid=o.operator
	JOIN pg_catalog.pg_namespace n ON n.oid=op.oprnamespace
	WHERE n.nspname<>'pg_catalog'
) OR EXISTS (
	SELECT 1 FROM pg_catalog.pg_depend d
	JOIN pg_catalog.pg_operator op ON d.refclassid='pg_catalog.pg_operator'::regclass AND op.oid=d.refobjid
	JOIN pg_catalog.pg_namespace n ON n.oid=op.oprnamespace
	WHERE n.nspname<>'pg_catalog' AND (
		d.classid='pg_catalog.pg_class'::regclass AND EXISTS (
			SELECT 1 FROM target t JOIN pg_catalog.pg_index i ON i.indrelid=t.oid WHERE i.indexrelid=d.objid)
		OR d.classid='pg_catalog.pg_constraint'::regclass AND EXISTS (
			SELECT 1 FROM target t JOIN pg_catalog.pg_constraint cn ON cn.conrelid=t.oid WHERE cn.oid=d.objid)
		OR d.classid='pg_catalog.pg_attrdef'::regclass AND EXISTS (
			SELECT 1 FROM target t JOIN pg_catalog.pg_attrdef a ON a.adrelid=t.oid WHERE a.oid=d.objid)
	)
)"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statements_parse_as_in_go() {
        let accepted = [
            "UPDATE public.items SET name = 'x', note = NULL WHERE id = 1 AND flag IS NOT NULL;",
            "insert into \"S\".\"T\" (a, \"b\") values ({{v}}, -1.5e3)",
            "DELETE FROM s.t WHERE id = {{id}}",
            "UPDATE s.t SET a = TRUE WHERE b IS NULL",
        ];
        for sql in accepted {
            assert!(parse(sql, Dialect::Postgres).is_some(), "{sql}");
        }
        let refused = [
            "",
            "UPDATE t SET a = 1 WHERE b = 2",
            "UPDATE s.t SET a = 1",
            "UPDATE s.t SET a = 1 WHERE b = NULL",
            "UPDATE s.t SET a = 1, a = 2 WHERE b = 1",
            "DELETE FROM s.t WHERE id = 1 OR id = 2",
            "DELETE FROM s.t WHERE select = 1",
            "DELETE FROM s.t WHERE id = 1 -- x",
            "DELETE FROM s.t WHERE id = 1x",
            "DELETE FROM s.t WHERE id = 01",
            "DELETE FROM s.t WHERE id = 'unterminated",
            "DELETE FROM s.t WHERE id = 1;;",
            "DELETE FROM s.t WHERE id = a{{b}}",
            "DELETE FROM s.t WHERE id = 1\u{1}",
            "INSERT INTO s.t (a) VALUES (1, 2)",
            "INSERT s.t (a) VALUES (1)",
        ];
        for sql in refused {
            assert!(parse(sql, Dialect::Postgres).is_none(), "{sql}");
        }
        let statement = parse("UPDATE \"Sch\".Tab SET \"Name\" = '' WHERE Id = +5", Dialect::Postgres).unwrap();
        assert_eq!(statement.object, Object { schema: "Sch".into(), name: "tab".into(), kind: "table".into() });
        assert_eq!(statement.assignments[0].name, "Name");
        assert_eq!(statement.predicates[0].name, "id");
        assert_eq!(statement.predicates[0].raw, Literal::Value(Raw::Number("5".into())));
        // PostgreSQL has no hex literal and no backquoted names; `\x` text stays text.
        assert!(parse("DELETE FROM s.t WHERE id = X'00'", Dialect::Postgres).is_none());
        assert!(parse("DELETE FROM `s`.t WHERE id = 1", Dialect::Postgres).is_none());
        assert!(parse("DELETE FROM s.t WHERE id = '\\x00'", Dialect::Postgres).is_some());
    }

    /// The MySQL cases of `TestParseNativeSQLWrite`: backquoted names keep their case, `X'..'` is bytes, and a
    /// backslash in a string is refused because the two escape modes read it differently.
    #[test]
    fn mysql_statements_parse_as_in_go() {
        let statement = parse("UPDATE `App`.Items SET `Name` = X'0aFF', b = x'' WHERE Id = 'it''s'", Dialect::Mysql).unwrap();
        assert_eq!(statement.object, Object { schema: "App".into(), name: "Items".into(), kind: "table".into() });
        assert_eq!(statement.assignments[0].raw, Literal::Value(Raw::Bytes(vec![0x0a, 0xff])));
        assert_eq!(statement.assignments[1].raw, Literal::Value(Raw::Bytes(Vec::new())));
        assert_eq!(statement.predicates[0].name, "Id");
        assert_eq!(statement.predicates[0].raw, Literal::Value(Raw::Text("it's".into())));
        for sql in [
            "DELETE FROM \"s\".t WHERE id = 1",
            "DELETE FROM s.t WHERE id = 'a\\b'",
            "DELETE FROM s.t WHERE id = X'0'",
            "DELETE FROM s.t WHERE id = X'+f'",
            "DELETE FROM s.t WHERE id = X 'ff'",
            "DELETE FROM s.t WHERE id = X'ff' 'ff'",
            "DELETE FROM s.t WHERE id = X",
        ] {
            assert!(parse(sql, Dialect::Mysql).is_none(), "{sql}");
        }
        assert!(parse("DELETE FROM s.t WHERE X = 1 AND Xy = 2", Dialect::Mysql).is_some());
    }

    #[test]
    fn real_parameters_keep_their_value() {
        assert_eq!(real_number("+.5"), "0.5");
        assert_eq!(real_number("001."), "1");
        assert_eq!(real_number("-0012.50e-3"), "-12.50e-3");
        assert_eq!(real_number("7"), "7");
    }

    /// Pinned while the Go build still matched it byte for byte in the live tests.
    #[test]
    fn the_review_digest_is_pinned() {
        let sql = "UPDATE \"şema\".\"tablö\" SET name = {{name}} WHERE id = 1";
        let preimages = vec!["a".repeat(64), "b".repeat(64)];
        let without = digest(sql, "production", "identity-1", &"c".repeat(64), &preimages, None);
        assert_eq!(without, "1961937e9d77f8abd7fe08f6d9b9d476847851a99e0ed9e6e688beba1b79232b");
        let parameters = BTreeMap::from([
            ("name".to_owned(), Parameter { kind: Some("text".into()), text: Some("Zoë".into()) }),
            ("other".to_owned(), Parameter { kind: Some("null".into()), text: None }),
        ]);
        let with = digest(sql, "production", "identity-1", &"c".repeat(64), &preimages, Some(&parameters));
        assert_eq!(with, "84cc6570e58944498e4c3171121efee254cd32c3f011845370e431c8fbb41d91");
    }
}
