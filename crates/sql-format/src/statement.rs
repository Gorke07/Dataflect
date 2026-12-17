use std::ops::Range;

use super::{DOCUMENT_LIMIT, Engine, word};
use crate::lexer::{Kind, Lexer, Token};

const COMPOUND: &str = "Select a complete SQL statement explicitly when using a compound statement.";
const SCRIPT_COMPOUND: &str = "Compound statements are unavailable when running a SQL script.";

/// Maximum number of statements that can be isolated from a SQL script.
pub const MAX_SCRIPT_STATEMENTS: usize = 8;

/// Find the exact UTF-8 byte range of the SQL statement at the caret.
///
/// Include a terminating semicolon and comments inside the statement. Ignore
/// ordinary surrounding trivia, but preserve optimizer hints. A caret in a
/// gap selects the previous statement, or the first statement for leading
/// trivia. A caret at the exact start of a subsequent statement selects it.
///
/// This function only finds boundaries. The database must still validate the
/// selected statement before executing it.
///
/// # Errors
/// Returns an error for an invalid caret, an oversized draft, or when the
/// statement cannot be isolated without guessing about the SQL dialect.
pub fn statement_at(sql: &str, engine: Engine, caret: usize) -> Result<Option<Range<usize>>, &'static str> {
    if sql.len() > DOCUMENT_LIMIT || sql.contains('\0') || !sql.is_char_boundary(caret) {
        return Err("Use a valid SQL draft and caret position.");
    }
    let mut lexer = Lexer::new(sql, engine);
    let mut previous = None;
    loop {
        match next_statement_start(&mut lexer) {
            Ok(Some((start, token))) => {
                if caret < start && previous.is_some() {
                    return Ok(previous);
                }
                let end = scan_statement(&mut lexer, engine, &token, false)?;
                if caret < end {
                    return Ok(Some(start..end));
                }
                previous = Some(start..end);
            }
            Ok(None) => return Ok(previous),
            Err(_) if caret < lexer.position() && previous.is_some() => return Ok(previous),
            Err(error) => return Err(error),
        }
    }
}

/// Return the ordered, half-open byte ranges of every statement in a script.
/// Ordinary surrounding comments, whitespace, and empty statements are
/// omitted. Hints, internal comments, and terminating semicolons are retained.
/// The caller must still validate that each statement is allowed to execute.
///
/// # Errors
/// Returns an error for oversized drafts, ambiguous boundaries, unsupported
/// compound statements, or more than [`MAX_SCRIPT_STATEMENTS`] statements.
pub fn statement_spans(sql: &str, engine: Engine) -> Result<Vec<Range<usize>>, &'static str> {
    if sql.len() > DOCUMENT_LIMIT || sql.contains('\0') {
        return Err("Use a valid SQL script within the editor limit.");
    }
    let mut lexer = Lexer::new(sql, engine);
    let mut spans = Vec::new();
    while let Some((start, first)) = next_statement_start(&mut lexer)? {
        if spans.len() == MAX_SCRIPT_STATEMENTS {
            return Err("Run at most 8 SQL statements at once.");
        }
        let end = scan_statement(&mut lexer, engine, &first, true)?;
        spans.push(start..end);
    }
    Ok(spans)
}

fn next_statement_start<'a>(lexer: &mut Lexer<'a>) -> Result<Option<(usize, Token<'a>)>, &'static str> {
    let mut hint = None;
    while let Some(token) = lexer.next_token()? {
        match token.kind {
            Kind::Comment => {
                if token.text.starts_with("/*+") {
                    hint.get_or_insert(token.start);
                }
            }
            Kind::Semicolon => hint = None,
            _ => return Ok(Some((hint.unwrap_or(token.start), token))),
        }
    }
    Ok(None)
}

fn scan_statement(lexer: &mut Lexer<'_>, engine: Engine, first: &Token<'_>, script: bool) -> Result<usize, &'static str> {
    let mut create = word(first, "CREATE");
    if script && (engine == Engine::Postgres && word(first, "DO") || engine == Engine::Mysql && word(first, "DECLARE")) {
        return Err(SCRIPT_COMPOUND);
    }
    if engine == Engine::Mysql && mysql_compound_head(first) {
        return Err(COMPOUND);
    }
    let sqlite_explain = engine == Engine::Sqlite && word(first, "EXPLAIN");
    let mut sqlite_trigger_header = engine == Engine::Sqlite && create;
    let mut trigger = Trigger::None;
    let mut second = true;
    let mut end = first.start + first.text.len();
    while let Some(token) = lexer.next_token()? {
        if token.kind == Kind::Comment {
            if token.text.starts_with("/*+") {
                end = token.start + token.text.len();
            }
            continue;
        }
        let top = lexer.depth() == 0;
        if engine == Engine::Mysql && top && (create && mysql_create_compound(&token) || second && token.text == ":") {
            return Err(COMPOUND);
        }
        if script && engine == Engine::Postgres && top && create && postgres_create_compound(&token) {
            return Err(SCRIPT_COMPOUND);
        }
        second = false;

        if top && sqlite_explain && !create && word(&token, "CREATE") {
            create = true;
            sqlite_trigger_header = true;
            continue;
        }
        if sqlite_trigger_header {
            if word(&token, "TRIGGER") {
                if script {
                    return Err(SCRIPT_COMPOUND);
                }
                trigger = Trigger::Header;
            } else if word(&token, "TEMP") || word(&token, "TEMPORARY") {
                continue;
            }
            sqlite_trigger_header = false;
        }
        if trigger == Trigger::Ended && token.kind != Kind::Semicolon {
            return Err(COMPOUND);
        }
        if top && word(&token, "BEGIN") && create {
            match trigger {
                Trigger::Header => trigger = Trigger::Body,
                Trigger::None => return Err(COMPOUND),
                _ => {}
            }
        } else if top && trigger == Trigger::AfterInner && word(&token, "END") {
            trigger = Trigger::Ended;
        } else if trigger == Trigger::AfterInner && token.kind != Kind::Semicolon {
            trigger = Trigger::Body;
        }
        end = token.start + token.text.len();
        if token.kind == Kind::Semicolon {
            if !top {
                return Err(COMPOUND);
            }
            match trigger {
                Trigger::None | Trigger::Ended => return Ok(end),
                Trigger::Header => return Err(COMPOUND),
                Trigger::Body | Trigger::AfterInner => trigger = Trigger::AfterInner,
            }
        }
    }
    match trigger {
        Trigger::None | Trigger::Ended => Ok(end),
        _ => Err(COMPOUND),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Trigger {
    None,
    Header,
    Body,
    AfterInner,
    Ended,
}

fn mysql_compound_head(token: &Token<'_>) -> bool {
    ["BEGIN", "CASE", "FOR", "IF", "LOOP", "REPEAT", "WHILE"].iter().any(|keyword| word(token, keyword))
}

fn mysql_create_compound(token: &Token<'_>) -> bool {
    ["EVENT", "FUNCTION", "PACKAGE", "PROCEDURE", "TRIGGER"].iter().any(|keyword| word(token, keyword))
}

fn postgres_create_compound(token: &Token<'_>) -> bool {
    ["FUNCTION", "PROCEDURE", "RULE", "TRIGGER"].iter().any(|keyword| word(token, keyword))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn selected(sql: &str, engine: Engine) -> Result<Option<String>, &'static str> {
        let (before, after) = sql.split_once('^').expect("caret marker");
        let draft = [before, after].concat();
        statement_at(&draft, engine, before.len()).map(|range| range.map(|range| draft[range].to_owned()))
    }

    #[test]
    fn selects_exact_bounds_at_statement_edges_and_in_trivia() {
        for (script, expected) in [
            ("^ -- note\n SELECT 1;\nSELECT 2;", "SELECT 1;"),
            ("SELECT 1^;\nSELECT 2;", "SELECT 1;"),
            ("SELECT 1;^SELECT 2;", "SELECT 2;"),
            ("SELECT 1;^ \n/* gap */ SELECT 2;", "SELECT 1;"),
            ("SELECT 1; \n/* g^ap */ SELECT 2;", "SELECT 1;"),
            ("SELECT 1; \n/* gap */ ^SELECT 2;", "SELECT 2;"),
            ("SELECT 1; \nSELECT '🌱';^ /* tail */", "SELECT '🌱';"),
            ("SELECT 1; \nSELECT 2 /* ta^il */  ", "SELECT 2"),
            ("; ; ^SELECT /* inner */ 1 ;", "SELECT /* inner */ 1 ;"),
        ] {
            assert_eq!(selected(script, Engine::Sqlite), Ok(Some(expected.to_owned())), "{script}");
        }
        assert_eq!(selected("^ /* hello */ ; -- tail", Engine::Sqlite), Ok(None));
    }

    #[test]
    fn accepts_only_valid_utf8_offsets() {
        assert!(statement_at("SELECT '🌱'", Engine::Sqlite, 9).is_err());
        assert!(statement_at("SELECT 1", Engine::Sqlite, 99).is_err());
        assert_eq!(selected("SELECT 'ab🌱^ç';", Engine::Sqlite), Ok(Some("SELECT 'ab🌱ç';".to_owned())));
    }

    #[test]
    fn postgres_dollar_bodies_nested_comments_and_arrays_keep_internal_tokens() {
        let expected = "WITH a AS (SELECT $$x;y$$ AS v) SELECT ARRAY[1,2], v /* outer /* ;) */ ; */ FROM a;";
        let input = format!("SELECT 1; ^{expected} SELECT 3;");
        assert_eq!(selected(&input, Engine::Postgres), Ok(Some(expected.to_owned())));
        let expected = "DO $body$ BEGIN RAISE NOTICE ';'; END; $body$;";
        assert_eq!(selected(&format!("^ {expected} SELECT 2;"), Engine::Postgres), Ok(Some(expected.to_owned())));
        assert_eq!(selected("SELECT 1; SELECT E'it\\'s; a'^;", Engine::Postgres), Ok(Some("SELECT E'it\\'s; a';".to_owned())));
    }

    #[test]
    fn sql_server_caret_preserves_bracket_names_nested_comments_and_unicode_strings() {
        let first = "SELECT [na]];mé], [parens(,)] /* outer /* ; ) */ inner */ FROM [dbo].[ta]]ble];";
        let second = "SELECT N'it''s; \\', \"a;\"\"b\" FROM [dbo].[go];";
        let sql = format!("{first}\n-- gap\r{second}");
        let spans = statement_spans(&sql, Engine::SqlServer).unwrap();
        assert_eq!(spans.iter().map(|span| &sql[span.clone()]).collect::<Vec<_>>(), [first, second]);
        let caret = sql.find("mé").unwrap() + "mé".len();
        assert_eq!(statement_at(&sql, Engine::SqlServer, caret).unwrap(), Some(spans[0].clone()));
        assert_eq!(statement_at(&sql, Engine::SqlServer, spans[1].start).unwrap(), Some(spans[1].clone()));
    }

    #[test]
    fn sql_server_caret_rejects_unfinished_names_and_client_commands() {
        for input in ["SELECT [not]] ^closed;", "SELECT ^`table`;", "SELECT 1;\nGO 2\nSELECT ^2;", ":r file.sql\nSELECT ^1;"] {
            assert!(selected(input, Engine::SqlServer).is_err(), "{input}");
        }
        assert_eq!(selected("SELECT ^1;\nGO", Engine::SqlServer), Ok(Some("SELECT 1;".to_owned())));
    }

    #[test]
    fn refuses_selected_ambiguous_quotes_and_accepts_prior_complete_sql() {
        for engine in [Engine::Postgres, Engine::Mysql] {
            assert!(selected("SELECT 'a\\'; ^SELECT 2; -- '", engine).is_err());
            assert_eq!(selected("SELECT ^1; SELECT 'a\\'; SELECT 2; -- '", engine), Ok(Some("SELECT 1;".to_owned())));
            assert_eq!(selected("SELECT 1;^ \n SELECT 'unfinished", engine), Ok(Some("SELECT 1;".to_owned())));
            assert!(selected("SELECT 1; SELECT 'un^finished", engine).is_err());
        }
        assert!(selected("SELECT ^(1;", Engine::Sqlite).is_err());
    }

    #[test]
    fn preserves_hints_and_refuses_executable_comments() {
        assert_eq!(selected("/* ignored */ /*+ HINT */ ^SELECT 1;", Engine::Mysql), Ok(Some("/*+ HINT */ SELECT 1;".to_owned())));
        assert_eq!(selected("^SELECT /*+ HINT */ 1", Engine::Mysql), Ok(Some("SELECT /*+ HINT */ 1".to_owned())));
        assert!(selected("/*! SELECT 1; */ ^SELECT 2;", Engine::Mysql).is_err());
        assert!(selected("/*M! SELECT 1; */ ^SELECT 2;", Engine::Mysql).is_err());
    }

    #[test]
    fn sqlite_trigger_body_is_a_single_span_and_ctes_continue_to_work() {
        let body = "CREATE TEMP TRIGGER audit AFTER INSERT ON t BEGIN SELECT CASE WHEN 1 THEN 2 END; UPDATE t SET b=1; END;";
        assert_eq!(selected(&format!("^ {body} SELECT 5;"), Engine::Sqlite), Ok(Some(body.to_owned())));
        assert_eq!(
            selected(&format!("{body} ^WITH a AS (SELECT 1) SELECT * FROM a;"), Engine::Sqlite),
            Ok(Some("WITH a AS (SELECT 1) SELECT * FROM a;".to_owned()))
        );
        assert_eq!(
            selected(&format!("{}^ UPDATE t SET b=1; END; SELECT 5;", body.split_once(" UPDATE").unwrap().0), Engine::Sqlite),
            Ok(Some(body.to_owned()))
        );
        assert!(selected("CREATE TRIGGER a AFTER INSERT ON t BEGIN SELECT ^5; SELECT 9;", Engine::Sqlite).is_err());
        assert_eq!(
            selected("EXPLAIN CREATE TRIGGER a AFTER INSERT ON t BEGIN SELECT 5; SELECT ^9; END;", Engine::Sqlite),
            Ok(Some("EXPLAIN CREATE TRIGGER a AFTER INSERT ON t BEGIN SELECT 5; SELECT 9; END;".to_owned()))
        );
    }

    #[test]
    fn unknown_compound_boundaries_never_expose_interior_selects() {
        for (engine, sql) in [
            (Engine::Mysql, "BEGIN NOT ATOMIC SELECT 1; SELECT ^2; END;"),
            (Engine::Mysql, "outer_label: BEGIN NOT ATOMIC SELECT 1; SELECT ^2; END;"),
            (Engine::Mysql, "CREATE PROCEDURE f() IF TRUE THEN SELECT 1; SELECT ^2; END IF;"),
            (Engine::Mysql, "CREATE DEFINER=root EVENT f ON SCHEDULE AT CURRENT_TIMESTAMP DO BEGIN SELECT 1; SELECT ^2; END;"),
            (Engine::Postgres, "CREATE FUNCTION f() RETURNS int LANGUAGE SQL BEGIN ATOMIC SELECT 1; SELECT ^2; END;"),
        ] {
            assert_eq!(selected(sql, engine), Err(COMPOUND), "{sql}");
        }
    }

    #[test]
    fn script_spans_preserve_exact_dialect_boundaries_and_hints() {
        for (engine, script, expected) in [
            (
                Engine::Sqlite,
                "; -- before\n SELECT '🌱;ç', [a;b]; ;\nWITH c AS (SELECT 2) SELECT * FROM c /* trailing */",
                ["SELECT '🌱;ç', [a;b];", "WITH c AS (SELECT 2) SELECT * FROM c"],
            ),
            (
                Engine::Postgres,
                "SELECT $s$one;two$s$;\r\n/* outer /* hello; */ world */ SELECT ARRAY[1, 2] /* internal */;",
                ["SELECT $s$one;two$s$;", "SELECT ARRAY[1, 2] /* internal */;"],
            ),
            (
                Engine::Mysql,
                "# before\n SELECT /*+ HINT */ ';'; \n /* ignored */ /*+ NEXT */ SELECT `a;b` # tail",
                ["SELECT /*+ HINT */ ';';", "/*+ NEXT */ SELECT `a;b`"],
            ),
        ] {
            let spans = statement_spans(script, engine).expect("exact SQL spans");
            assert!(spans.windows(2).all(|pair| pair[0].end < pair[1].start));
            assert!(spans.iter().all(|range| script.is_char_boundary(range.start) && script.is_char_boundary(range.end)));
            assert_eq!(spans.into_iter().map(|range| &script[range]).collect::<Vec<_>>(), expected);
        }
        assert!(statement_spans("; /* comment */ ; -- end", Engine::Sqlite).unwrap().is_empty());
        assert_eq!(statement_spans("SELECT 1;SELECT 2;", Engine::Sqlite).unwrap(), [0..9, 9..18]);
    }

    #[test]
    fn script_split_rejects_the_entire_document_for_an_ambiguous_tail() {
        for engine in [Engine::Sqlite, Engine::Postgres, Engine::Mysql] {
            for invalid in ["SELECT 1; SELECT 'unfinished", "SELECT 1; /* over", "SELECT 1; SELECT (2", "SELECT 1; SELECT (2; 3)"] {
                assert!(statement_spans(invalid, engine).is_err(), "{engine:?} {invalid}");
                assert_eq!(statement_at(invalid, engine, 0), Ok(Some(0..9)));
            }
        }
        for engine in [Engine::Postgres, Engine::Mysql] {
            assert!(statement_spans("SELECT 1; SELECT 'a\\'; SELECT 2; -- '", engine).is_err());
        }
    }

    #[test]
    fn script_split_rejects_known_compounds_and_client_directives() {
        for (engine, tail) in [
            (Engine::Sqlite, "CREATE TEMP TRIGGER audit AFTER INSERT ON t BEGIN SELECT 2; SELECT 3; END;"),
            (Engine::Sqlite, "EXPLAIN CREATE TRIGGER audit AFTER INSERT ON t BEGIN SELECT 2; END;"),
            (Engine::Sqlite, ".read local.sql"),
            (Engine::Postgres, "DO $$ BEGIN RAISE NOTICE 'hello;'; END; $$;"),
            (Engine::Postgres, "CREATE FUNCTION f() RETURNS int LANGUAGE SQL AS $$ SELECT 1; $$;"),
            (Engine::Mysql, "outer_label: BEGIN NOT ATOMIC SELECT 2; SELECT 3; END;"),
            (Engine::Mysql, "CREATE PROCEDURE p() IF TRUE THEN SELECT 2; END IF;"),
            (Engine::Mysql, "/*M! SELECT 2; */ SELECT 3;"),
            (Engine::Mysql, "DELIMITER //\n SELECT 2 //"),
        ] {
            assert!(statement_spans(&format!("SELECT 1;\n{tail}"), engine).is_err(), "{engine:?} {tail}");
        }
    }

    #[test]
    fn script_split_counts_nonempty_statements_and_bounds_the_document() {
        let mut sql = "SELECT 1; ; -- skip\n".repeat(MAX_SCRIPT_STATEMENTS);
        assert_eq!(statement_spans(&sql, Engine::Sqlite).unwrap().len(), MAX_SCRIPT_STATEMENTS);
        sql.push_str("SELECT 2");
        assert!(statement_spans(&sql, Engine::Sqlite).is_err());
        assert!(statement_spans(&" ".repeat(DOCUMENT_LIMIT + 1), Engine::Sqlite).is_err());
        assert!(statement_spans("SELECT 1;\0 SELECT 2;", Engine::Sqlite).is_err());
    }
}
