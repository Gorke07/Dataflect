//! The read-only check of a PostgreSQL workspace query or query plan (`checkReadQuery` in `query.go`, workspace and
//! explain purposes): a lexer that skips comments and quoted text and looks at the words.
//!
//! The check is a guard in front of a read-only transaction, not the security boundary. A native reply reports
//! every rejection as `failed`, so only the decision matters, not the message; only a diagnosis tells text that
//! does not lex apart from other rejections.

/// Why a statement fails the check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rejection {
    /// The text does not lex: a comment, dollar-quoted string or quoted text is not closed (`readSQLLexError`).
    Lexical,
    /// Any other reason.
    Other,
}

/// Whether `statement` passes the workspace check for PostgreSQL.
pub fn read_query_allowed(statement: &str) -> bool {
    check(statement.as_bytes(), false).is_ok()
}

/// Whether `statement` passes the check for a query plan (`explainQuery`): one SELECT or WITH query.
pub fn explain_allowed(statement: &str) -> bool {
    explain_check(statement).is_ok()
}

/// Whether `statement` passes the check for bound parameters or the statement at the cursor (`boundQuery`,
/// `cursorQuery`): one read-only SELECT, WITH, VALUES, SHOW or TABLE statement.
pub fn bound_allowed(statement: &str) -> bool {
    !statement.contains('\0')
        && check(statement.as_bytes(), true).is_ok_and(|leading| matches!(leading.as_str(), "SELECT" | "WITH" | "VALUES" | "SHOW" | "TABLE"))
}

/// The check for a query plan, with the reason for a rejection.
pub fn explain_check(statement: &str) -> Result<(), Rejection> {
    if statement.contains('\0') {
        return Err(Rejection::Other);
    }
    let leading = check(statement.as_bytes(), true)?;
    if leading == "SELECT" || leading == "WITH" { Ok(()) } else { Err(Rejection::Other) }
}

/// The statement's leading word when it passes the check. `single` is Go's check for every purpose but the
/// workspace: one statement, no writing words, and nothing but a word to start it.
fn check(text: &[u8], single: bool) -> Result<String, Rejection> {
    use Rejection::{Lexical, Other};
    let mut leading: Option<String> = None;
    let mut previous = String::new();
    let mut ended = false;
    let mut index = 0;
    while index < text.len() {
        let rest = &text[index..];
        let char = text[index];
        if matches!(char, b' ' | b'\t' | b'\n' | b'\r' | b'\x0c') {
            index += 1;
        } else if rest.starts_with(b"--") {
            index = match rest.iter().position(|&byte| byte == b'\r' || byte == b'\n') {
                Some(newline) => index + newline + 1,
                None => text.len(),
            };
        } else if rest.starts_with(b"/*") {
            // Executable comments belong to MySQL and MariaDB; they are refused everywhere.
            if rest.starts_with(b"/*!") || rest.len() >= 4 && rest[..4].eq_ignore_ascii_case(b"/*M!") {
                return Err(Other);
            }
            index += nested_comment_end(rest).ok_or(Lexical)?;
        } else if ended {
            return Err(Other);
        } else if char == b';' {
            if single && leading.is_none() {
                return Err(Other);
            }
            ended = single;
            index += 1;
        } else if char == b'$' {
            if single && leading.is_none() {
                return Err(Other);
            }
            let delimiter = dollar_quote_delimiter(rest);
            if delimiter == 0 {
                index += 1;
                continue;
            }
            let end = find(&rest[delimiter..], &rest[..delimiter]).ok_or(Lexical)?;
            index += delimiter * 2 + end;
        } else if matches!(char, b'\'' | b'"' | b'`') {
            if leading.is_none() {
                return Err(Other);
            }
            index = quoted_end(text, index, char, false).ok_or(Lexical)?;
        } else if keyword_char(char) {
            let start = index;
            while index < text.len() && (keyword_char(text[index]) || text[index] == b'$') {
                index += 1;
            }
            let token = upper(&text[start..index]);
            if token == "INTO" {
                return Err(Other);
            }
            let escape_string = token == "E" && text.get(index) == Some(&b'\'');
            if leading.is_none() {
                leading = Some(token.clone());
            }
            if single {
                match token.as_str() {
                    "INSERT" | "UPDATE" | "DELETE" | "MERGE" => return Err(Other),
                    "SHARE" if previous == "FOR" => return Err(Other),
                    _ => {}
                }
                previous = token;
            }
            if escape_string {
                index = escape_string_end(text, index).ok_or(Lexical)?;
            }
        } else {
            if single && leading.is_none() {
                return Err(Other);
            }
            index += 1;
        }
    }
    leading.filter(|leading| matches!(leading.as_str(), "SELECT" | "WITH" | "SHOW" | "VALUES" | "EXPLAIN" | "TABLE")).ok_or(Other)
}

/// Go's `strings.ToUpper` of a token; invalid UTF-8 stays as it is, as Go keeps such bytes.
fn upper(token: &[u8]) -> String {
    String::from_utf8_lossy(token).to_uppercase()
}

/// `isKeywordChar`: ASCII letters, digits, `_` and any byte of a non-ASCII character.
pub(crate) fn keyword_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte >= 0x80
}

pub(crate) fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|window| window == needle)
}

/// The length of a PostgreSQL block comment at the start of `text`, nested comments included.
pub(crate) fn nested_comment_end(text: &[u8]) -> Option<usize> {
    let mut depth = 1;
    let mut index = 2;
    while index + 1 < text.len() {
        match &text[index..index + 2] {
            b"/*" => {
                depth += 1;
                index += 1;
            }
            b"*/" => {
                depth -= 1;
                if depth == 0 {
                    return Some(index + 2);
                }
                index += 1;
            }
            _ => {}
        }
        index += 1;
    }
    None
}

/// The length of the dollar-quote delimiter at the start of `text` (`$$` or `$tag$`), or 0 when there is none.
pub(crate) fn dollar_quote_delimiter(text: &[u8]) -> usize {
    if text.len() < 2 {
        return 0;
    }
    if text[1] == b'$' {
        return 2;
    }
    if !keyword_char(text[1]) || text[1].is_ascii_digit() {
        return 0;
    }
    for (index, &byte) in text.iter().enumerate().skip(2) {
        if byte == b'$' {
            return index + 1;
        }
        if !keyword_char(byte) {
            break;
        }
    }
    0
}

/// The index after the quoted text that starts at `start`, where a doubled delimiter stands for itself.
pub(crate) fn quoted_end(text: &[u8], start: usize, delimiter: u8, backslash_escapes: bool) -> Option<usize> {
    let mut index = start + 1;
    while index < text.len() {
        if backslash_escapes && text[index] == b'\\' {
            index += 1;
        } else if text[index] == delimiter {
            if text.get(index + 1) == Some(&delimiter) {
                index += 1;
            } else {
                return Some(index + 1);
            }
        }
        index += 1;
    }
    None
}

/// The end of an `E'...'` string, including the continuations PostgreSQL joins across a line break
/// (`postgresEscapeStringEnd`).
pub(crate) fn escape_string_end(text: &[u8], mut start: usize) -> Option<usize> {
    loop {
        let end = quoted_end(text, start, b'\'', true)?;
        let mut newline = false;
        let mut next = end;
        while next < text.len() {
            let char = text[next];
            if matches!(char, b' ' | b'\t' | b'\n' | b'\r' | b'\x0c' | b'\x0b') {
                newline = newline || char == b'\r' || char == b'\n';
                next += 1;
            } else if text[next..].starts_with(b"--") {
                match text[next..].iter().position(|&byte| byte == b'\r' || byte == b'\n') {
                    Some(line_end) => next += line_end,
                    None => return Some(end),
                }
            } else {
                break;
            }
        }
        if !newline || next == text.len() || text[next] != b'\'' {
            return Some(end);
        }
        start = next;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_statements_pass() {
        for sql in [
            "SELECT 1",
            "  select 1;",
            "with a as (select 1) select * from a",
            "SHOW search_path",
            "VALUES (1)",
            "TABLE pg_class",
            "EXPLAIN SELECT 1",
            "-- note\nSELECT 1",
            "/* a /* nested */ comment */ SELECT 1",
            "SELECT $$it's$$, $tag$x$tag$",
            "SELECT 'a''b', \"Col\"",
            "SELECT E'it\\'s'",
            "SELECT 1; SELECT 2",
            "SELECT $1",
        ] {
            assert!(read_query_allowed(sql), "{sql}");
        }
    }

    /// `TestPostgresReadQueriesAcceptDialectQuoting` in `main_test.go`.
    #[test]
    fn go_dialect_quoting_cases() {
        for sql in ["/* outer /* inner */ INTO */ SELECT $$INTO$$", "SELECT $memo$INTO 'literal'$memo$", "SELECT E'it\\'s INTO a literal'"] {
            assert!(read_query_allowed(sql), "{sql}");
        }
    }

    #[test]
    fn other_statements_are_refused() {
        for sql in [
            "",
            "   ",
            "-- only a comment",
            "INSERT INTO t VALUES (1)",
            "SELECT 1 INTO t",
            "select * into t from s",
            "UPDATE t SET a = 1",
            "'x' SELECT",
            "\"t\"",
            "SELECT /* open",
            "SELECT $$open",
            "SELECT 'open",
            "SELECT E'open\\'",
            "/*! SELECT 1 */ SELECT 1",
            "/*M! SELECT 1 */ SELECT 1",
            "CALL p()",
            "DO $$ begin end $$",
        ] {
            assert!(!read_query_allowed(sql), "{sql}");
        }
    }

    /// The PostgreSQL and engine-neutral cases of `TestExplainSQLGuard` in `explain_test.go`.
    #[test]
    fn go_explain_guard_cases() {
        assert!(explain_allowed(r"/* outer /* inner */ tail */ SELECT $tag$;DELETE$tag$, E'\'; UPDATE', column$tag$ FROM sample;"));
        assert!(explain_allowed("SELECT 'it''s literal; DELETE' FROM sample"));
        for sql in [
            "SELECT 1; /* harmless */ DELETE FROM sample",
            "SELECT 1; SELECT 2",
            "SELECT 1;;",
            "; SELECT 1",
            "EXPLAIN SELECT 1",
            "SELECT 1\0",
            "SELECT 'open",
            "EXPLAIN ANALYZE SELECT 1",
            "WITH changed AS (UPDATE sample SET id = 1 RETURNING id) SELECT id FROM changed",
            "SELECT * FROM sample FOR /* comment */ SHARE",
            "SELECT 1; -- comment\rSELECT 2",
            "/*!80000 ANALYZE */ SELECT 1",
            "SELECT 1; /*M! SELECT 2 */",
        ] {
            assert!(!explain_allowed(sql), "{sql:?}");
        }
        // The workspace check alone takes several statements and writing words in a read-only transaction.
        assert!(read_query_allowed("SELECT 1; SELECT 2") && read_query_allowed("WITH d AS (DELETE FROM t RETURNING 1) SELECT 1"));
    }
}
