use crate::Engine;

const MAX_NESTING: usize = 256;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Kind {
    Word,
    Open,
    Close,
    Comma,
    Semicolon,
    Comment,
    Opaque,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Token<'a> {
    pub(super) text: &'a str,
    pub(super) start: usize,
    pub(super) kind: Kind,
}

const CLIENT_SCRIPT: &str = "SQL client commands and script delimiters cannot be formatted.";
const UNCLOSED_QUOTE: &str = "Close the quoted SQL text before formatting.";
const AMBIGUOUS_QUOTE: &str = "The quote boundary depends on the database's SQL string mode.";
const DELIMITERS: &str = "Close matching SQL parentheses and brackets before formatting.";

pub(super) fn tokenize(sql: &str, engine: Engine) -> Result<Vec<Token<'_>>, &'static str> {
    let mut tokens = Vec::new();
    let mut lexer = Lexer::new(sql, engine);
    while let Some(token) = lexer.next_token()? {
        tokens.push(token);
    }
    Ok(tokens)
}

pub(super) struct Lexer<'a> {
    sql: &'a str,
    engine: Engine,
    openings: Vec<u8>,
    start: usize,
    line_start: bool,
    statement_head: bool,
}

impl<'a> Lexer<'a> {
    pub(super) fn new(sql: &'a str, engine: Engine) -> Self {
        Self { sql, engine, openings: Vec::new(), start: 0, line_start: true, statement_head: true }
    }

    pub(super) fn position(&self) -> usize {
        self.start
    }

    pub(super) fn depth(&self) -> usize {
        self.openings.len()
    }

    pub(super) fn next_token(&mut self) -> Result<Option<Token<'a>>, &'static str> {
        while self.start < self.sql.len() {
            let rest = &self.sql[self.start..];
            let first = rest.as_bytes()[0];
            if !sql_space(self.engine, first) {
                return self.consume_token(rest, first).map(Some);
            }
            self.line_start |= matches!(first, b'\r' | b'\n');
            self.start += 1;
        }
        if !self.openings.is_empty() {
            return Err(DELIMITERS);
        }
        Ok(None)
    }

    fn consume_token(&mut self, rest: &'a str, first: u8) -> Result<Token<'a>, &'static str> {
        let Self { sql, engine, openings, start, line_start, statement_head } = self;
        let (length, kind) = token(rest, *engine)?;
        let text = &rest[..length];
        if text.starts_with("{{")
            && (sql.as_bytes()[..*start].last().copied().is_some_and(identifier_byte) || rest.as_bytes().get(length).copied().is_some_and(identifier_byte))
        {
            return Err("Separate SQL parameters from adjacent words or numbers.");
        }
        if kind == Kind::Word && client_command(text, *engine, *statement_head, *line_start)
            || *engine == Engine::Sqlite
                && first == b'.'
                && rest.as_bytes().get(1).is_some_and(|byte| !byte.is_ascii_digit())
                && (*statement_head || *line_start)
            || *engine == Engine::SqlServer && first == b':' && *line_start
            || first == b'/' && text == "/" && *line_start && at_line_end(&rest[length..])
            || *engine == Engine::Mysql && matches!(text, "$$" | "//") && (*statement_head || at_line_end(&rest[length..]))
        {
            return Err(CLIENT_SCRIPT);
        }
        match kind {
            Kind::Open => {
                if openings.len() == MAX_NESTING {
                    return Err("SQL expressions are nested too deeply to format.");
                }
                openings.push(if first == b'(' { b')' } else { b']' });
                *statement_head = false;
            }
            Kind::Close => {
                if openings.pop() != Some(first) {
                    return Err(DELIMITERS);
                }
                *statement_head = false;
            }
            Kind::Semicolon => *statement_head = openings.is_empty(),
            Kind::Comment => {}
            _ => *statement_head = false,
        }
        let token = Token { text, start: *start, kind };
        *line_start = false;
        *start += length;
        Ok(token)
    }
}

fn token(text: &str, engine: Engine) -> Result<(usize, Kind), &'static str> {
    let source = text.as_bytes();
    let first = source[0];
    if line_comment(engine, source) {
        let end = if matches!(engine, Engine::Postgres | Engine::SqlServer) { text.find(['\r', '\n']) } else { text.find('\n') };
        return Ok((end.unwrap_or(source.len()), Kind::Comment));
    }
    if text.starts_with("/*") {
        if engine == Engine::Mysql && (text.starts_with("/*!") || text.get(..4).is_some_and(|prefix| prefix.eq_ignore_ascii_case("/*M!"))) {
            return Err("Executable MySQL comments cannot be formatted.");
        }
        return block_comment_end(source, matches!(engine, Engine::Postgres | Engine::SqlServer)).map(|end| (end, Kind::Comment));
    }
    if text.starts_with("{{") {
        return parameter_end(source).map(|end| (end, Kind::Opaque));
    }
    if engine == Engine::Postgres && first == b'$' {
        if let Some(delimiter) = dollar_delimiter(text) {
            let rest = &text[delimiter.len()..];
            let close = rest.find(delimiter).ok_or("Close the dollar-quoted SQL string before formatting.")?;
            return Ok((delimiter.len() * 2 + close, Kind::Opaque));
        }
        if source.get(1).is_some_and(u8::is_ascii_digit) {
            return Ok((1 + source[1..].iter().take_while(|byte| byte.is_ascii_digit()).count(), Kind::Opaque));
        }
    }
    if engine == Engine::Sqlite
        && matches!(first, b':' | b'@' | b'$' | b'#')
        && let Some(end) = sqlite_named_bind_end(source)?
    {
        return Ok((end, Kind::Opaque));
    }
    if engine == Engine::Sqlite && first == b'?' {
        return Ok((1 + source[1..].iter().take_while(|byte| byte.is_ascii_digit()).count(), Kind::Opaque));
    }
    if engine == Engine::Mysql && first == b'@' {
        let start = 1 + usize::from(source.get(1) == Some(&b'@'));
        if let Some(&mark @ (b'\'' | b'"' | b'`')) = source.get(start) {
            return string_end(source, start, engine, quote_mode(engine, mark)).map(|end| (end, Kind::Opaque));
        }
        let length = source[start..].iter().take_while(|&&byte| identifier_byte(byte) || byte == b'.').count();
        if length != 0 {
            return Ok((start + length, Kind::Opaque));
        }
    }
    if engine == Engine::Postgres
        && text.get(..2).is_some_and(|prefix| prefix.eq_ignore_ascii_case("U&"))
        && source.get(2).is_some_and(|byte| matches!(byte, b'\'' | b'"'))
    {
        return string_end(source, 2, engine, QuoteMode::Standard).map(|end| (end, Kind::Opaque));
    }
    match first {
        b'\\' => Err(CLIENT_SCRIPT),
        b'(' => Ok((1, Kind::Open)),
        b'[' if engine == Engine::SqlServer => quote_end(source, 0, b']', false).map(|end| (end, Kind::Opaque)).ok_or(UNCLOSED_QUOTE),
        b'[' if engine != Engine::Sqlite => Ok((1, Kind::Open)),
        b')' | b']' => Ok((1, Kind::Close)),
        b',' => Ok((1, Kind::Comma)),
        b';' => Ok((1, Kind::Semicolon)),
        b'[' => text.find(']').map(|end| (end + 1, Kind::Opaque)).ok_or(UNCLOSED_QUOTE),
        b'`' if engine == Engine::Postgres => Err("Use double quotes for PostgreSQL identifiers."),
        b'`' if engine == Engine::SqlServer => Err("Use brackets or double quotes for SQL Server identifiers."),
        b'\'' | b'"' | b'`' => string_end(source, 0, engine, quote_mode(engine, first)).map(|end| (end, Kind::Opaque)),
        b'0'..=b'9' => Ok((number_end(source), Kind::Opaque)),
        b'.' if source.get(1).is_some_and(u8::is_ascii_digit) => Ok((number_end(source), Kind::Opaque)),
        _ if identifier_start(first) || engine == Engine::Mysql && first == b'$' => {
            let end = 1 + source[1..].iter().take_while(|&&byte| identifier_byte(byte)).count();
            let word = &text[..end];
            if let Some(&mark @ (b'\'' | b'"')) = source.get(end) {
                if mark == b'\'' && engine == Engine::Postgres && word.eq_ignore_ascii_case("E") {
                    return string_end(source, end, engine, QuoteMode::Escape).map(|end| (end, Kind::Opaque));
                }
                if (mark == b'\'' || engine == Engine::Mysql) && is_string_prefix(word, engine) {
                    return string_end(source, end, engine, quote_mode(engine, mark)).map(|end| (end, Kind::Opaque));
                }
            }
            Ok((end, Kind::Word))
        }
        _ if operator_byte(first) => {
            let mut end = 1;
            while source.get(end).is_some_and(|&byte| operator_byte(byte)) && !line_comment(engine, &source[end..]) && !source[end..].starts_with(b"/*") {
                end += 1;
            }
            Ok((end, Kind::Opaque))
        }
        _ => Ok((text.chars().next().expect("nonempty token input").len_utf8(), Kind::Opaque)),
    }
}

fn sql_space(engine: Engine, byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\r' | b'\n' | b'\x0c') || byte == b'\x0b' && engine != Engine::Sqlite
}

fn at_line_end(suffix: &str) -> bool {
    suffix.bytes().take_while(|byte| !matches!(byte, b'\r' | b'\n')).all(|byte| sql_space(Engine::Postgres, byte))
}

fn client_command(word: &str, engine: Engine, statement_head: bool, line_start: bool) -> bool {
    match engine {
        Engine::Postgres => statement_head && word.eq_ignore_ascii_case("COPY"),
        Engine::SqlServer => (statement_head || line_start) && word.eq_ignore_ascii_case("GO"),
        Engine::Mysql if line_start || statement_head => {
            ["DELIMITER", "SOURCE", "SYSTEM", "TEE", "NOTEE", "PAGER", "NOPAGER", "CHARSET", "CONNECT", "REHASH", "QUIT", "EXIT"]
                .iter()
                .any(|command| word.eq_ignore_ascii_case(command))
        }
        _ => false,
    }
}

fn line_comment(engine: Engine, source: &[u8]) -> bool {
    engine == Engine::Mysql && source.starts_with(b"#")
        || source.starts_with(b"--") && (engine != Engine::Mysql || source.get(2).is_none_or(|&byte| byte <= b' ' || byte == 0x7f))
}

fn block_comment_end(source: &[u8], nested: bool) -> Result<usize, &'static str> {
    let (mut end, mut depth) = (2, 1);
    while end + 1 < source.len() {
        match &source[end..end + 2] {
            b"/*" if nested => {
                depth += 1;
                end += 2;
            }
            b"*/" => {
                depth -= 1;
                end += 2;
                if depth == 0 {
                    return Ok(end);
                }
            }
            _ => end += 1,
        }
    }
    Err("Close the SQL comment before formatting.")
}

fn parameter_end(source: &[u8]) -> Result<usize, &'static str> {
    let name_start = |byte: u8| byte.is_ascii_alphabetic() || byte == b'_';
    let length = source[2..].iter().take_while(|&&byte| name_start(byte) || byte.is_ascii_digit()).count();
    if !(1..=64).contains(&length) || !name_start(source[2]) || !source[2 + length..].starts_with(b"}}") {
        return Err("Use {{name}} for SQL parameters before formatting.");
    }
    Ok(4 + length)
}

fn identifier_start(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || byte == b'_' || byte >= 0x80
}

fn identifier_byte(byte: u8) -> bool {
    identifier_start(byte) || byte.is_ascii_digit() || byte == b'$'
}

fn dollar_delimiter(text: &str) -> Option<&str> {
    let source = text.as_bytes();
    if source.get(1) == Some(&b'$') {
        return Some(&text[..2]);
    }
    if !source.get(1).copied().is_some_and(identifier_start) {
        return None;
    }
    let end = 1 + source[1..].iter().take_while(|&&byte| byte != b'$' && identifier_byte(byte)).count();
    (source.get(end) == Some(&b'$')).then(|| &text[..=end])
}

fn sqlite_named_bind_end(source: &[u8]) -> Result<Option<usize>, &'static str> {
    let (mut end, mut named) = (1, false);
    while end < source.len() {
        if identifier_byte(source[end]) {
            named = true;
            end += 1;
        } else if source[end..].starts_with(b"::") {
            end += 2;
        } else {
            break;
        }
    }
    if !named {
        return Ok(None);
    }
    if source.get(end) == Some(&b'(') {
        let suffix = &source[end + 1..];
        let close = suffix.iter().position(|&byte| byte == b')' || sql_space(Engine::Sqlite, byte) || byte == b'\x0b');
        let Some(close) = close.filter(|&index| suffix[index] == b')') else {
            return Err("Close the SQLite named parameter before formatting.");
        };
        end += close + 2;
    }
    Ok(Some(end))
}

fn is_string_prefix(word: &str, engine: Engine) -> bool {
    if engine == Engine::SqlServer {
        return word.eq_ignore_ascii_case("N");
    }
    word.eq_ignore_ascii_case("X")
        || engine != Engine::Sqlite && (word.eq_ignore_ascii_case("B") || word.eq_ignore_ascii_case("N"))
        || engine == Engine::Mysql && word.starts_with('_') && word.len() > 1
}

#[derive(Clone, Copy)]
enum QuoteMode {
    Standard,
    Escape,
    Ambiguous,
}

fn quote_mode(engine: Engine, mark: u8) -> QuoteMode {
    match (engine, mark) {
        (Engine::Postgres, b'\'') | (Engine::Mysql, b'\'' | b'"') => QuoteMode::Ambiguous,
        _ => QuoteMode::Standard,
    }
}

fn string_end(source: &[u8], start: usize, engine: Engine, mode: QuoteMode) -> Result<usize, &'static str> {
    let mut segment = start;
    loop {
        let ordinary = || quote_end(source, segment, source[segment], false);
        let escaped = || quote_end(source, segment, source[segment], true);
        let end = match mode {
            QuoteMode::Standard => ordinary(),
            QuoteMode::Escape => escaped(),
            QuoteMode::Ambiguous => {
                let ordinary = ordinary();
                if ordinary != escaped() {
                    return Err(AMBIGUOUS_QUOTE);
                }
                ordinary
            }
        }
        .ok_or(UNCLOSED_QUOTE)?;
        if engine != Engine::Postgres || source[start] != b'\'' {
            return Ok(end);
        }
        // A newline joins PostgreSQL string segments, including E strings,
        // which retain their escape behavior through all joined segments.
        match postgres_string_continuation(source, end) {
            Some(next) => segment = next,
            None => return Ok(end),
        }
    }
}

fn quote_end(source: &[u8], start: usize, mark: u8, backslashes: bool) -> Option<usize> {
    let mut index = start + 1;
    while index < source.len() {
        if backslashes && source[index] == b'\\' {
            index += 2;
        } else if source[index] == mark {
            if source.get(index + 1) == Some(&mark) {
                index += 2;
            } else {
                return Some(index + 1);
            }
        } else {
            index += 1;
        }
    }
    None
}

fn postgres_string_continuation(source: &[u8], mut next: usize) -> Option<usize> {
    let mut newline = false;
    while let Some(&byte) = source.get(next) {
        if sql_space(Engine::Postgres, byte) {
            newline |= matches!(byte, b'\r' | b'\n');
            next += 1;
        } else if source[next..].starts_with(b"--") {
            next += source[next..].iter().position(|byte| matches!(byte, b'\r' | b'\n'))?;
        } else {
            return (newline && byte == b'\'').then_some(next);
        }
    }
    None
}

fn number_end(source: &[u8]) -> usize {
    let digit = |byte: &&u8| byte.is_ascii_digit() || **byte == b'_';
    let mut end = source.iter().take_while(digit).count();
    if source.get(end) == Some(&b'.') && source.get(end + 1) != Some(&b'.') {
        end += 1 + source[end + 1..].iter().take_while(digit).count();
    }
    if source.get(end).is_some_and(|byte| matches!(byte, b'e' | b'E')) {
        let exponent = end + 1;
        let start = exponent + usize::from(source.get(exponent).is_some_and(|byte| matches!(byte, b'+' | b'-')));
        let count = source[start..].iter().take_while(digit).count();
        if count > 0 {
            end = start + count;
        }
    }
    // Keep radix literals and adjacent identifier bytes intact. Formatting
    // must not turn a malformed numeric token into a valid word sequence.
    end + source[end..].iter().take_while(|&&byte| identifier_byte(byte)).count()
}

fn operator_byte(byte: u8) -> bool {
    b"+-*/<>=~!@#%^&|?:.".contains(&byte)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parts(sql: &str, engine: Engine) -> Vec<(Kind, &str)> {
        tokenize(sql, engine)
            .unwrap()
            .into_iter()
            .map(|token| {
                assert_eq!(&sql[token.start..token.start + token.text.len()], token.text);
                (token.kind, token.text)
            })
            .collect()
    }

    #[test]
    fn postgres_preserves_escape_continuations_dollar_strings_and_array_nesting() {
        let sql = r#"SELECT E'a\\b' -- continued
'c\'d', $tag_文$; {{x}}$tag_文$, ARRAY[$17, 2], "İsim"->>{{field}} /* a /* b */ c */;"#;
        assert_eq!(
            parts(sql, Engine::Postgres),
            vec![
                (Kind::Word, "SELECT"),
                (
                    Kind::Opaque,
                    r#"E'a\\b' -- continued
'c\'d'"#
                ),
                (Kind::Comma, ","),
                (Kind::Opaque, "$tag_文$; {{x}}$tag_文$"),
                (Kind::Comma, ","),
                (Kind::Word, "ARRAY"),
                (Kind::Open, "["),
                (Kind::Opaque, "$17"),
                (Kind::Comma, ","),
                (Kind::Opaque, "2"),
                (Kind::Close, "]"),
                (Kind::Comma, ","),
                (Kind::Opaque, "\"İsim\""),
                (Kind::Opaque, "->>"),
                (Kind::Opaque, "{{field}}"),
                (Kind::Comment, "/* a /* b */ c */"),
                (Kind::Semicolon, ";"),
            ]
        );
    }

    #[test]
    fn sqlite_keeps_bracket_identifiers_and_native_bind_names_together() {
        let sql = "SELECT [weird;name], `a``b`, ?123, $name::path(func), :value, X'fe' -- x\rFROM x";
        let tokens = parts(sql, Engine::Sqlite);
        for text in ["[weird;name]", "`a``b`", "?123", "$name::path(func)", ":value", "X'fe'"] {
            assert!(tokens.contains(&(Kind::Opaque, text)), "{text}");
        }
        assert_eq!(tokens.last(), Some(&(Kind::Comment, "-- x\rFROM x")));
    }

    #[test]
    fn mysql_distinguishes_comments_operators_and_variables() {
        let sql = "SELECT 1--2, @from, @@global.version, _utf8mb4'a''b', `a``b` # line\n-- comment\n";
        let tokens = parts(sql, Engine::Mysql);
        for text in ["--", "@from", "@@global.version", "_utf8mb4'a''b'", "`a``b`"] {
            assert!(tokens.contains(&(Kind::Opaque, text)), "{text}");
        }
        assert!(tokens.contains(&(Kind::Comment, "# line")));
        assert!(tokens.contains(&(Kind::Comment, "-- comment")));
    }

    #[test]
    fn refuses_incomplete_ambiguous_or_client_specific_lexing() {
        for (engine, sql) in [
            (Engine::Postgres, "SELECT 'incomplete"),
            (Engine::Postgres, r"SELECT 'a\'b'"),
            (Engine::Postgres, "SELECT (ARRAY[1,2)]"),
            (Engine::Postgres, "SELECT $tag$unclosed"),
            (Engine::Postgres, "SELECT 1 \\g"),
            (Engine::Sqlite, "SELECT [unclosed"),
            (Engine::Sqlite, "SELECT $param::suffix(unclosed"),
            (Engine::Sqlite, "SELECT {{}}"),
            (Engine::Sqlite, "SELECT x{{param}}"),
            (Engine::Sqlite, "SELECT {{param}}x"),
            (Engine::Sqlite, ".read file.sql"),
            (Engine::Mysql, r"SELECT 'a\'b'"),
            (Engine::Mysql, "SELECT 1 /*!50100 + 2 */"),
            (Engine::Mysql, "SELECT 1 /*m!100100 + 2 */"),
            (Engine::Mysql, "DELIMITER //\nSELECT 1//"),
            (Engine::Mysql, "SELECT 1;\n/\n"),
        ] {
            assert!(tokenize(sql, engine).is_err(), "{engine:?} {sql:?}");
        }
    }
}
