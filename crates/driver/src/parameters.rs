//! `{{name}}` SQL parameters of a PostgreSQL workspace query (`query_parameters.go`): where they are in the text and
//! the statement with `$N` markers in their place.

use crate::sql_check::{Dialect, Rejection, dollar_quote_delimiter, escape_string_end, find, keyword_char, line_comment, nested_comment_end, quoted_end};

/// Distinct names a query may use (`maxQueryParameterNames`).
const MAX_NAMES: usize = 24;
/// The longest name (`maxQueryParameterNameBytes`).
const MAX_NAME_BYTES: usize = 64;
/// Occurrences a query may use (`maxQueryParameterOccurrences`).
const MAX_OCCURRENCES: usize = 128;

/// The longest value (`maxQueryParameterValueBytes`).
const MAX_VALUE_BYTES: usize = 4096;
/// All values together (`maxQueryParameterTotalBytes`).
const MAX_TOTAL_BYTES: usize = 48 * 1024;

/// A parameter value as the editor sends it (`queryParameter`).
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Parameter {
    #[serde(default)]
    pub(crate) kind: Option<String>,
    #[serde(default)]
    pub(crate) text: Option<String>,
}

/// The statement with `$N` markers, the text sent for each marker (`None` for NULL) and the distinct names in order.
pub struct Bound {
    pub sql: String,
    pub arguments: Vec<Option<String>>,
    pub required: Vec<String>,
}

/// `finiteNumber`: a decimal number Go's `ParseFloat` reads as finite, without hexadecimal or underscores.
pub(crate) fn finite_number(text: &str) -> Option<f64> {
    if text.contains(['_', 'x', 'X', 'p', 'P']) {
        return None;
    }
    text.parse::<f64>().ok().filter(|number| number.is_finite())
}

/// `parseQueryParameter`: the text sent for a value of its kind, checked as Go parses it. Integers, reals and
/// booleans go as the text of the parsed value, which the server reads back as the same value pgx would send.
fn argument(parameter: &Parameter) -> Result<Option<String>, ()> {
    let text = parameter.text.as_deref().unwrap_or_default();
    if text.len() > MAX_VALUE_BYTES || text.contains('\0') {
        return Err(());
    }
    match parameter.kind.as_deref().unwrap_or_default() {
        "text" => Ok(Some(text.to_owned())),
        "null" if text.is_empty() => Ok(None),
        "integer" => text.parse::<i64>().map(|number| Some(number.to_string())).map_err(|_| ()),
        "real" => finite_number(text).map(|number| Some(number.to_string())).ok_or(()),
        "boolean" if text == "true" || text == "false" => Ok(Some(text.to_owned())),
        _ => Err(()),
    }
}

/// The cast that keeps a scalar's native type in an otherwise untyped projection; text and NULL are left to the
/// server's inference.
fn cast(parameter: Option<&Parameter>) -> &'static str {
    match parameter.and_then(|parameter| parameter.kind.as_deref()) {
        Some("integer") => "::bigint",
        Some("real") => "::double precision",
        Some("boolean") => "::boolean",
        _ => "",
    }
}

/// `bindQueryParameterSites` for PostgreSQL. Without values it only finds the names; with values every name must
/// have one and no value may be left over.
pub fn bind(statement: &str, sites: &[Site], values: Option<&std::collections::BTreeMap<String, Parameter>>) -> Result<Bound, ()> {
    if sites.is_empty() {
        if values.is_some_and(|values| !values.is_empty()) {
            return Err(());
        }
        return Ok(Bound { sql: statement.to_owned(), arguments: Vec::new(), required: Vec::new() });
    }
    let mut required: Vec<String> = Vec::new();
    let mut parsed: std::collections::HashMap<&str, Option<String>> = std::collections::HashMap::new();
    let mut total = 0;
    for site in sites {
        if parsed.contains_key(site.name.as_str()) {
            continue;
        }
        if required.len() == MAX_NAMES {
            return Err(());
        }
        required.push(site.name.clone());
        let Some(values) = values else {
            parsed.insert(&site.name, None);
            continue;
        };
        let value = values.get(&site.name).ok_or(())?;
        total += value.text.as_deref().map_or(0, str::len);
        if total > MAX_TOTAL_BYTES {
            return Err(());
        }
        parsed.insert(&site.name, argument(value)?);
    }
    if values.is_some_and(|values| values.len() != required.len()) {
        return Err(());
    }
    let sql = rewrite(statement, sites, values);
    let arguments = if values.is_some() { sites.iter().map(|site| parsed[site.name.as_str()].clone()).collect() } else { Vec::new() };
    Ok(Bound { sql, arguments, required })
}

/// `rewriteQueryParameters` for PostgreSQL: each site becomes its `$N` marker, cast for integer, real and boolean
/// values.
pub fn rewrite(statement: &str, sites: &[Site], values: Option<&std::collections::BTreeMap<String, Parameter>>) -> String {
    let mut sql = String::with_capacity(statement.len());
    let mut previous = 0;
    for (index, site) in sites.iter().enumerate() {
        sql.push_str(&statement[previous..site.start]);
        let cast = cast(values.and_then(|values| values.get(&site.name)));
        if cast.is_empty() {
            sql.push_str(&marker(index));
        } else {
            sql.push_str(&format!("({}{cast})", marker(index)));
        }
        previous = site.end;
    }
    sql.push_str(&statement[previous..]);
    sql
}

/// The values of a script's parameters in the order of `required` (`parseNativeScriptParameters`): exactly one
/// value per name, within the total size.
pub fn script_values(
    required: &[String],
    values: Option<&std::collections::BTreeMap<String, Parameter>>,
) -> Option<std::collections::HashMap<String, Option<String>>> {
    if values.map_or(0, std::collections::BTreeMap::len) != required.len() {
        return None;
    }
    let mut parsed = std::collections::HashMap::new();
    let mut total = 0;
    for name in required {
        let value = values?.get(name);
        total += value.and_then(|value| value.text.as_deref()).map_or(0, str::len);
        let value = value?;
        if total > MAX_TOTAL_BYTES {
            return None;
        }
        parsed.insert(name.clone(), argument(value).ok()?);
    }
    Some(parsed)
}

/// `decodeNativeQueryParameters`' rule for a script's parameter names: at most 24, each an ASCII letter or
/// underscore followed by up to 63 letters, digits or underscores.
pub fn valid_script_names<'a>(names: impl ExactSizeIterator<Item = &'a String>) -> bool {
    let count = names.len();
    let mut names = names;
    count > 0
        && count <= MAX_NAMES
        && names.all(|name| {
            let bytes = name.as_bytes();
            !bytes.is_empty() && bytes.len() <= MAX_NAME_BYTES && letter(bytes[0]) && bytes[1..].iter().all(|&byte| letter(byte) || byte.is_ascii_digit())
        })
}

/// One `{{name}}` in the statement, by byte range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Site {
    pub start: usize,
    pub end: usize,
    pub name: String,
}

/// `sqlIdentifierByte`.
fn identifier_byte(byte: u8) -> bool {
    keyword_char(byte) || byte == b'$'
}

/// `queryParameterLetter`.
fn letter(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || byte == b'_'
}

/// Why the sites of a statement could not be found.
#[derive(Debug, PartialEq, Eq)]
pub enum SiteError {
    /// The text does not lex.
    Lexical,
    /// More than 128 occurrences (`errQueryParameterOccurrences`).
    Occurrences,
    /// A malformed or adjacent `{{name}}`, or `$N` where it is not allowed.
    Other,
}

/// The parameter sites of a PostgreSQL statement (`queryParameterSites`), skipping comments and quoted text. A
/// statement that also uses `$N` cannot use `{{name}}`.
pub fn sites(statement: &str) -> Result<Vec<Site>, Rejection> {
    scan_sites(statement, false).map_err(|error| if error == SiteError::Lexical { Rejection::Lexical } else { Rejection::Other })
}

/// The parameter sites of a statement in `dialect` (`queryParameterSites`). A MySQL statement that also uses `?`
/// cannot use `{{name}}`.
pub fn sites_in(statement: &str, dialect: Dialect) -> Result<Vec<Site>, Rejection> {
    scan_sites_in(statement, false, dialect).map_err(|error| if error == SiteError::Lexical { Rejection::Lexical } else { Rejection::Other })
}

/// `scanQueryParameterSites`: with `reject_native_bind`, `$N` is refused even without any `{{name}}`.
pub fn scan_sites(statement: &str, reject_native_bind: bool) -> Result<Vec<Site>, SiteError> {
    scan_sites_in(statement, reject_native_bind, Dialect::Postgres)
}

/// [`scan_sites`] in `dialect`.
pub fn scan_sites_in(statement: &str, reject_native_bind: bool, dialect: Dialect) -> Result<Vec<Site>, SiteError> {
    use SiteError::{Lexical, Occurrences, Other};
    let postgres = dialect == Dialect::Postgres;
    let (escapes, ansi_quotes) = match dialect {
        Dialect::Postgres => (false, false),
        Dialect::MySql { backslash_escapes, ansi_quotes } => (backslash_escapes, ansi_quotes),
    };
    let text = statement.as_bytes();
    let mut sites = Vec::new();
    let mut native_bind = false;
    let mut index = 0;
    while index < text.len() {
        let rest = &text[index..];
        let char = rest[0];
        if line_comment(rest, postgres) {
            let newline = if postgres { rest.iter().position(|&byte| byte == b'\r' || byte == b'\n') } else { rest.iter().position(|&byte| byte == b'\n') };
            index = match newline {
                Some(newline) => index + newline + 1,
                None => text.len(),
            };
        } else if rest.starts_with(b"/*") {
            let end = if postgres { nested_comment_end(rest) } else { find(&rest[2..], b"*/").map(|end| end + 4) };
            index += end.ok_or(Lexical)?;
        } else if char == b'\'' || char == b'"' || char == b'`' && !postgres {
            let backslash = escapes && (char == b'\'' || char == b'"' && !ansi_quotes);
            index = quoted_end(text, index, char, backslash).ok_or(Lexical)?;
        } else if char == b'?' && !postgres {
            native_bind = true;
            index += 1;
        } else if char == b'$' && postgres {
            let delimiter = dollar_quote_delimiter(rest);
            if delimiter == 0 {
                native_bind = native_bind || rest.get(1).is_some_and(u8::is_ascii_digit);
                index += 1;
                continue;
            }
            let end = find(&rest[delimiter..], &rest[..delimiter]).ok_or(Lexical)?;
            index += delimiter * 2 + end;
        } else if rest.starts_with(b"{{") {
            if sites.len() == MAX_OCCURRENCES {
                return Err(Occurrences);
            }
            let site = site(statement, index).ok_or(Other)?;
            index = site.end;
            sites.push(site);
        } else if keyword_char(char) && !char.is_ascii_digit() {
            let start = index;
            index += 1;
            while index < text.len() && identifier_byte(text[index]) {
                index += 1;
            }
            if postgres && index == start + 1 && (char == b'e' || char == b'E') && text.get(index) == Some(&b'\'') {
                index = escape_string_end(text, index).ok_or(Lexical)?;
            }
        } else {
            index += 1;
        }
    }
    if native_bind && (reject_native_bind || !sites.is_empty()) {
        return Err(Other);
    }
    Ok(sites)
}

/// `readQueryParameterSite`: the `{{name}}` at `start`, standing apart from adjacent words.
pub(crate) fn site(statement: &str, start: usize) -> Option<Site> {
    let text = statement.as_bytes();
    let name_start = start + 2;
    let mut end = name_start;
    while end < text.len() && end - name_start < MAX_NAME_BYTES {
        let char = text[end];
        if !letter(char) && (end == name_start || !char.is_ascii_digit()) {
            break;
        }
        end += 1;
    }
    if end == name_start || !text[end..].starts_with(b"}}") {
        return None;
    }
    if start > 0 && identifier_byte(text[start - 1]) || end + 2 < text.len() && identifier_byte(text[end + 2]) {
        return None;
    }
    Some(Site { start, end: end + 2, name: statement[name_start..end].to_owned() })
}

/// A parameter value as go-sql-driver sends it in a prepared statement (`parseQueryParameter`'s Go value).
#[derive(Debug, Clone, PartialEq)]
pub enum Typed {
    Null,
    Integer(i64),
    Real(f64),
    Boolean(bool),
    Text(String),
    /// An unsigned 64-bit integer, which MySQL's binary protocol flags as unsigned.
    Unsigned(u64),
    /// Raw bytes, which go-sql-driver sends as a string without conversion.
    Bytes(Vec<u8>),
}

/// The typed value of a parameter that [`bind`] accepted.
pub fn typed(parameter: &Parameter) -> Result<Typed, ()> {
    Ok(match (parameter.kind.as_deref().unwrap_or_default(), argument(parameter)?) {
        (_, None) => Typed::Null,
        ("integer", Some(text)) => Typed::Integer(text.parse().map_err(|_| ())?),
        ("real", Some(text)) => Typed::Real(finite_number(&text).ok_or(())?),
        ("boolean", Some(text)) => Typed::Boolean(text == "true"),
        (_, Some(text)) => Typed::Text(text),
    })
}

/// `rewriteQueryParameters` for MySQL: each site becomes `?`.
pub fn rewrite_marks(statement: &str, sites: &[Site]) -> String {
    let mut sql = String::with_capacity(statement.len());
    let mut previous = 0;
    for site in sites {
        sql.push_str(&statement[previous..site.start]);
        sql.push('?');
        previous = site.end;
    }
    sql.push_str(&statement[previous..]);
    sql
}

/// `$N` for the parameter at `index` (`postgresParameterMarker`).
pub fn marker(index: usize) -> String {
    format!("${}", index + 1)
}

/// The statement with each site replaced by its `$N` marker and no value bound (`bindQueryParameterSites` without
/// values): at most 24 distinct names.
pub fn discover(statement: &str, sites: &[Site]) -> Result<String, Rejection> {
    let mut names: Vec<&str> = Vec::new();
    for site in sites {
        if !names.contains(&site.name.as_str()) {
            if names.len() == MAX_NAMES {
                return Err(Rejection::Other);
            }
            names.push(&site.name);
        }
    }
    Ok(rewrite(statement, sites, None))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn go_parameter_sites() {
        let found = sites("SELECT {{a}}, '{{b}}', \"{{c}}\", $$ {{d}} $$, /* {{e}} */ {{a}} -- {{f}}\n, {{g_1}}").unwrap();
        let names: Vec<&str> = found.iter().map(|site| site.name.as_str()).collect();
        assert_eq!(names, ["a", "a", "g_1"]);
        assert_eq!(discover("SELECT {{a}}, {{b}}, {{a}}", &sites("SELECT {{a}}, {{b}}, {{a}}").unwrap()).unwrap(), "SELECT $1, $2, $3");
        assert_eq!(sites("SELECT E'{{x}}\\'' , {{y}}").unwrap().len(), 1);
        for (text, rejection) in [
            ("SELECT {{a}} /* open", Rejection::Lexical),
            ("SELECT {{a}}, 'open", Rejection::Lexical),
            ("SELECT {{a}}, $q$ open", Rejection::Lexical),
            ("SELECT {{a}}, $1", Rejection::Other),
            ("SELECT {{1a}}", Rejection::Other),
            ("SELECT x{{a}}", Rejection::Other),
            ("SELECT {{a}}y", Rejection::Other),
            ("SELECT {{a b}}", Rejection::Other),
        ] {
            assert_eq!(sites(text), Err(rejection), "{text}");
        }
        assert_eq!(sites("SELECT $1").unwrap(), []);
        let many: Vec<String> = (0..25).map(|index| format!("{{{{p{index}}}}}")).collect();
        let statement = format!("SELECT {}", many.join(", "));
        assert_eq!(discover(&statement, &sites(&statement).unwrap()), Err(Rejection::Other));
        let statement = format!("SELECT {}", vec!["{{p}}"; 129].join(", "));
        assert_eq!(sites(&statement), Err(Rejection::Other));
    }

    #[test]
    fn mysql_parameter_sites() {
        let mysql = Dialect::mysql("");
        let found = sites_in("SELECT {{a}}, '{{b}}\\'', `{{c}}`, $$ {{d}} $$, # {{e}}\n{{f}} -- {{g}}\n, /* {{h}} */ {{a}}", mysql).unwrap();
        let names: Vec<&str> = found.iter().map(|site| site.name.as_str()).collect();
        assert_eq!(names, ["a", "d", "f", "a"]);
        assert_eq!(rewrite_marks("SELECT {{a}}, {{b}}", &found[..0]), "SELECT {{a}}, {{b}}");
        let statement = "SELECT {{a}}, {{b}}, {{a}}";
        assert_eq!(rewrite_marks(statement, &sites_in(statement, mysql).unwrap()), "SELECT ?, ?, ?");
        assert_eq!(sites_in("SELECT {{a}}, ?", mysql), Err(Rejection::Other));
        assert_eq!(sites_in("SELECT ?", mysql), Ok(Vec::new()));
        assert_eq!(sites_in("SELECT {{a}}, '?'", mysql).unwrap().len(), 1);
        assert_eq!(sites_in("SELECT {{a}}, 'x\\'", mysql), Err(Rejection::Lexical));
        assert_eq!(sites_in("SELECT {{a}}, 'x\\'", Dialect::mysql("NO_BACKSLASH_ESCAPES")).unwrap().len(), 1);
        assert_eq!(sites_in("SELECT {{a}} --{{b}}", mysql).unwrap().len(), 2);
    }
}
