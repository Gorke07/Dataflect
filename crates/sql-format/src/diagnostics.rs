//! Local, dialect-aware fixes offered in the SQL editor.

use std::ops::Range;

use super::lexer::{Kind, Token, tokenize};
use super::{DOCUMENT_LIMIT, Engine, word};

/// A proposed NULL predicate edit in the original UTF-8 draft.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NullComparisonFix {
    pub range: Range<usize>,
    pub replacement: String,
    /// Whether the original predicate tested inequality.
    pub negated: bool,
}

/// Find a simple column-to-NULL comparison at the caret in a filter or join predicate.
///
/// SQL assignments and ambiguous expressions receive no edit. The replacement is local to
/// the comparison operator and NULL operand. The caller chooses whether to apply it.
pub fn null_comparison_fix(sql: &str, engine: Engine, caret: usize) -> Option<NullComparisonFix> {
    if sql.len() > DOCUMENT_LIMIT || !sql.is_char_boundary(caret) || !sql.as_bytes().windows(4).any(|s| s.eq_ignore_ascii_case(b"null")) {
        return None;
    }
    let tokens = tokenize(sql, engine).ok()?;
    let (index, pair) = tokens.windows(2).enumerate().find(|(_, pair)| {
        let [operator, null] = pair else { return false };
        operator.start <= caret && caret <= null.start + null.text.len() && word(null, "NULL")
    })?;
    let operator = pair[0];
    let null = pair[1];
    let negated = match operator.text {
        "=" => false,
        "==" if engine == Engine::Sqlite => false,
        "<>" | "!=" => true,
        _ => return None,
    };
    let mut left = tokens[..index].iter().rev().filter(|token| token.kind != Kind::Comment);
    let column = left.next()?;
    if !identifier(column, engine) {
        return None;
    }
    // Walk the optional relation/schema qualifier, then require a predicate boundary.
    let mut boundary = left.next()?;
    while boundary.text == "." {
        if !identifier(left.next()?, engine) {
            return None;
        }
        boundary = left.next()?;
    }
    while boundary.kind == Kind::Open && boundary.text == "(" {
        boundary = left.next()?;
    }
    if !["WHERE", "ON", "HAVING", "AND", "OR"].iter().any(|keyword| word(boundary, keyword)) {
        return None;
    }
    let statement = tokens[..index].rsplit(|token| token.kind == Kind::Semicolon).next()?;
    let head = statement.iter().find(|token| token.kind != Kind::Comment)?;
    if !["SELECT", "UPDATE", "DELETE", "WITH"].iter().any(|keyword| word(head, keyword)) {
        return None;
    }
    if let Some(after) = tokens[index + 2..].iter().find(|token| token.kind != Kind::Comment)
        && !matches!(after.kind, Kind::Close | Kind::Semicolon)
        && !["AND", "OR", "ORDER", "GROUP", "HAVING", "LIMIT", "OFFSET", "RETURNING", "UNION", "JOIN", "LEFT", "RIGHT", "INNER", "FULL", "FETCH", "FOR"]
            .iter()
            .any(|keyword| word(after, keyword))
    {
        return None;
    }
    let preceding_space = if column.start + column.text.len() == operator.start { " " } else { "" };
    let predicate = if negated { "IS NOT" } else { "IS" };
    let gap = &sql[operator.start + operator.text.len()..null.start];
    let gap = if gap.is_empty() { " " } else { gap };
    Some(NullComparisonFix {
        range: operator.start..null.start + null.text.len(),
        replacement: format!("{preceding_space}{predicate}{gap}{}", null.text),
        negated,
    })
}

fn identifier(token: &Token<'_>, engine: Engine) -> bool {
    (token.kind == Kind::Word && !["NULL", "TRUE", "FALSE"].iter().any(|keyword| word(token, keyword)))
        || (token.kind == Kind::Opaque
            && match token.text.as_bytes().first() {
                Some(b'"') => engine != Engine::Mysql,
                Some(b'`') => matches!(engine, Engine::Sqlite | Engine::Mysql),
                Some(b'[') => matches!(engine, Engine::Sqlite | Engine::SqlServer),
                _ => false,
            })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixes_only_the_caret_comparison_preserving_trivia_and_other_statements() {
        for (engine, sql, needle, expected) in [
            (Engine::Sqlite, "SELECT * FROM t WHERE a==NULL AND b != null;", "==NULL", "SELECT * FROM t WHERE a IS NULL AND b != null;"),
            (Engine::Postgres, "SELECT * FROM t WHERE t.\"Şehir\"<>\nNULL", "<>\nNULL", "SELECT * FROM t WHERE t.\"Şehir\" IS NOT\nNULL"),
            (Engine::Mysql, "SELECT 1; SELECT * FROM t WHERE `x`=null", "=null", "SELECT 1; SELECT * FROM t WHERE `x` IS null"),
            (Engine::SqlServer, "SELECT * FROM t WHERE ([x] != NULL);", "!= NULL", "SELECT * FROM t WHERE ([x] IS NOT NULL);"),
            (Engine::Postgres, "SELECT * FROM t JOIN u ON u.x = NULL", "= NULL", "SELECT * FROM t JOIN u ON u.x IS NULL"),
        ] {
            let mut result = sql.to_string();
            let fix = null_comparison_fix(sql, engine, sql.find(needle).unwrap() + needle.len()).unwrap();
            result.replace_range(fix.range, &fix.replacement);
            assert_eq!(result, expected);
        }
    }

    #[test]
    fn leaves_assignments_comments_literals_wildcards_and_dialect_operators_alone() {
        for (engine, sql) in [
            (Engine::Postgres, "UPDATE t SET x = NULL"),
            (Engine::Postgres, "SELECT $$ WHERE t.x=NULL $$"),
            (Engine::Sqlite, "SELECT ' WHERE t.x=NULL'"),
            (Engine::Sqlite, "SELECT * FROM t -- WHERE x=NULL"),
            (Engine::Mysql, "SELECT * FROM t # WHERE x=NULL"),
            (Engine::SqlServer, "SELECT [WHERE x=NULL] FROM t"),
            (Engine::Mysql, "SELECT * FROM t WHERE x <=> NULL"),
            (Engine::Mysql, "SELECT * FROM t WHERE \"literal\" = NULL"),
            (Engine::Sqlite, "SELECT * FROM t WHERE NULL = NULL"),
            (Engine::Postgres, "SELECT * FROM t WHERE x == NULL"),
            (Engine::Sqlite, "SELECT * FROM t WHERE x LIKE '%=NULL%'"),
            (Engine::Sqlite, "SELECT * FROM t WHERE x=NULL + 1"),
            (Engine::Postgres, "SELECT * FROM t WHERE x=NULL::int"),
            (Engine::Sqlite, "SELECT * FROM t WHERE t.*=NULL"),
            (Engine::Sqlite, "SELECT * FROM t WHERE x != /* =NULL */ NULL"),
        ] {
            for caret in 0..=sql.len() {
                assert!(null_comparison_fix(sql, engine, caret).is_none(), "{engine:?}: {sql} at {caret}");
            }
        }
    }
}
