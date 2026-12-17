//! The statements of a PostgreSQL script by byte range (`scanQuerySpans` in `query_cursor.go`): the one at the
//! editor's cursor, or all of them for a script run.

use serde::{Deserialize, Serialize};

use crate::sql_check::{dollar_quote_delimiter, escape_string_end, find, keyword_char, nested_comment_end, quoted_end};

/// A statement's byte range in the editor's text (`querySpan`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Span {
    pub start: usize,
    pub end: usize,
}

/// Why no statement could be found. Each is a refusal; the native reply does not tell them apart.
#[derive(Debug, PartialEq, Eq)]
pub struct Refused;

/// `cursorSQLSpace` for PostgreSQL.
fn space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | b'\x0c' | b'\x0b')
}

/// `unsupportedCursorStatement` for PostgreSQL.
fn unsupported_statement(word: &str) -> bool {
    matches!(word.to_ascii_uppercase().as_str(), "CREATE" | "BEGIN" | "COPY" | "DO")
}

/// Where the scan stops.
#[derive(Clone, Copy)]
pub enum Scan {
    /// The statement containing this byte offset (`queryAtCursor`).
    Cursor(usize),
    /// Every statement, at most this many (a negative cursor in Go).
    #[cfg_attr(not(test), expect(dead_code, reason = "used by the script run, ported next"))]
    All(usize),
}

/// `scanQuerySpans` for PostgreSQL.
pub fn scan(script: &str, scan: Scan) -> Result<Vec<Span>, Refused> {
    let text = script.as_bytes();
    let cursor = match scan {
        Scan::Cursor(cursor) => Some(cursor),
        Scan::All(_) => None,
    };
    if script.contains('\0') || cursor.is_some_and(|cursor| cursor > text.len() || !script.is_char_boundary(cursor)) {
        return Err(Refused);
    }
    let mut start: Option<usize> = None;
    let mut end = 0;
    let mut depth: i64 = 0;
    let mut last = Span { start: 0, end: 0 };
    let mut spans = Vec::new();
    let mut index = 0;
    while index < text.len() {
        let rest = &text[index..];
        let char = rest[0];
        if space(char) {
            index += 1;
            continue;
        }
        if rest.starts_with(b"--") {
            index = match rest.iter().position(|&byte| byte == b'\r' || byte == b'\n') {
                Some(newline) => index + newline + 1,
                None => text.len(),
            };
            continue;
        }
        if rest.starts_with(b"/*") {
            index += nested_comment_end(rest).ok_or(Refused)?;
            continue;
        }
        if char == b';' {
            index += 1;
            let Some(statement_start) = start else { continue };
            if depth != 0 {
                return Err(Refused);
            }
            last = Span { start: statement_start, end: index };
            match scan {
                Scan::All(limit) => {
                    if spans.len() == limit {
                        return Err(Refused);
                    }
                    spans.push(last);
                }
                Scan::Cursor(cursor) => {
                    if statement_start <= cursor && cursor < index {
                        return Ok(vec![last]);
                    }
                }
            }
            start = None;
            continue;
        }
        let leading = start.is_none();
        if leading {
            if cursor.is_some_and(|cursor| cursor < index) {
                return Err(Refused);
            }
            start = Some(index);
        }
        if char == b'\\' {
            return Err(Refused);
        } else if char == b'\'' || char == b'"' {
            index = quoted_end(text, index, char, false).ok_or(Refused)?;
        } else if char == b'$' {
            let delimiter = dollar_quote_delimiter(rest);
            if delimiter == 0 {
                index += 1;
            } else {
                let close = find(&rest[delimiter..], &rest[..delimiter]).ok_or(Refused)?;
                index += delimiter * 2 + close;
            }
        } else if keyword_char(char) && !char.is_ascii_digit() {
            let word_start = index;
            index += 1;
            while index < text.len() && (keyword_char(text[index]) || text[index] == b'$') {
                index += 1;
            }
            let word = &script[word_start..index];
            if cursor.is_some() && leading && unsupported_statement(word) {
                return Err(Refused);
            }
            if word.len() == 1 && (char == b'E' || char == b'e') && text.get(index) == Some(&b'\'') {
                index = escape_string_end(text, index).ok_or(Refused)?;
            }
        } else {
            match char {
                b'(' => depth += 1,
                b')' => depth -= 1,
                _ => {}
            }
            index += 1;
        }
        end = index;
    }
    match scan {
        Scan::All(limit) => {
            if depth != 0 || start.is_some() && spans.len() == limit {
                return Err(Refused);
            }
            if let Some(start) = start {
                spans.push(Span { start, end });
            }
            Ok(spans)
        }
        Scan::Cursor(cursor) => {
            if let Some(start) = start {
                last = Span { start, end };
            }
            if last.start <= cursor && cursor <= last.end && last.start < last.end { Ok(vec![last]) } else { Err(Refused) }
        }
    }
}

/// `queryAtCursor`.
pub fn at_cursor(script: &str, cursor: usize) -> Result<Span, Refused> {
    Ok(scan(script, Scan::Cursor(cursor))?[0])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn go_cursor_statements() {
        let script = "SELECT 1; SELECT 'a;b' ; -- c;\nSELECT $$;$$";
        assert_eq!(at_cursor(script, 0), Ok(Span { start: 0, end: 9 }));
        assert_eq!(at_cursor(script, 12), Ok(Span { start: 10, end: 24 }));
        assert_eq!(at_cursor(script, script.len()), Ok(Span { start: 31, end: script.len() }));
        // Between statements, on a comment, or past a finished one.
        assert_eq!(at_cursor(script, 25), Err(Refused));
        assert_eq!(at_cursor("SELECT 1;  ", 10), Err(Refused));
        assert_eq!(at_cursor("SELECT (1; 2)", 0), Err(Refused));
        assert_eq!(at_cursor("CREATE TABLE t ()", 0), Err(Refused));
        assert_eq!(at_cursor("\\d t", 0), Err(Refused));
        assert_eq!(at_cursor("SELECT 'é'", 9), Err(Refused));
        assert_eq!(at_cursor("SELECT 'open", 0), Err(Refused));
        assert_eq!(scan("SELECT 1; SELECT 2;; SELECT (3)", Scan::All(3)).unwrap().len(), 3);
        assert_eq!(scan("SELECT 1; SELECT 2; SELECT 3", Scan::All(2)), Err(Refused));
        assert_eq!(scan("SELECT (1", Scan::All(2)), Err(Refused));
        assert_eq!(scan("CREATE TABLE t ()", Scan::All(2)).unwrap(), [Span { start: 0, end: 17 }]);
    }
}
