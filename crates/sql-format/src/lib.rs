//! Conservative layout for the statements supported by the SQL editor.

mod diagnostics;
mod functions;
mod lexer;
mod statement;

pub use diagnostics::{NullComparisonFix, null_comparison_fix};
pub use functions::{builtin_function_candidates, common_function_candidates, timescale_function_candidates};
pub use statement::{MAX_SCRIPT_STATEMENTS, statement_at, statement_spans};

use std::ops::Range;

use lexer::{Kind, Token, tokenize};

const UNSUPPORTED: &str = "Format SELECT, WITH, VALUES, INSERT, UPDATE or DELETE statements.";
const INCOMPLETE: &str = "Finish the SQL statement before formatting it.";
const EDITOR_LIMIT: &str = "The SQL exceeds the editor limit.";
const TOKEN_BOUNDARIES: &str = "Formatting would change SQL token boundaries.";
const DRAFT_LIMIT: usize = 4096;

/// Maximum document size in UTF-8 bytes.
pub const DOCUMENT_LIMIT: usize = 128 * 1024;

/// SQL dialect used to recognize dialect-specific tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Engine {
    Sqlite,
    Postgres,
    Mysql,
    SqlServer,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormatEdit {
    /// Half-open UTF-8 byte range in the original SQL.
    pub range: Range<usize>,
    /// Whitespace to write in that range.
    pub replacement: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Head {
    Select,
    With,
    Values,
    Insert,
    Update,
    Delete,
}

impl Head {
    fn of(token: &Token<'_>) -> Option<Self> {
        for (keyword, head) in [
            ("SELECT", Self::Select),
            ("WITH", Self::With),
            ("VALUES", Self::Values),
            ("INSERT", Self::Insert),
            ("UPDATE", Self::Update),
            ("DELETE", Self::Delete),
        ] {
            if word(token, keyword) {
                return Some(head);
            }
        }
        None
    }
}

#[derive(Clone, Copy)]
enum Break {
    Clause,
    Item,
    Statement,
}

/// Format a SQL editor draft of at most 4096 characters with four-space indentation.
/// Returns `None` when no whitespace changes are needed.
///
/// # Errors
/// Returns an error for an unsupported, incomplete, oversized, or lexically ambiguous draft.
pub fn format(sql: &str, engine: Engine) -> Result<Option<String>, &'static str> {
    if !editor_compatible(sql) {
        return Err(EDITOR_LIMIT);
    }
    let tokens = tokenize(sql, engine)?;
    let edits = plan_edits(sql, engine, &tokens, "    ", None)?;
    if edits.is_empty() {
        return Ok(None);
    }
    let output = apply_edits(sql, &edits);
    if !editor_compatible(&output) {
        return Err(EDITOR_LIMIT);
    }
    verify_tokens(&output, engine, &tokens)?;
    Ok(Some(output))
}

fn editor_compatible(sql: &str) -> bool {
    sql.chars().count() <= DRAFT_LIMIT && !sql.chars().any(|ch| ch.is_control() && !matches!(ch, '\n' | '\r' | '\t'))
}

/// Return ordered whitespace-only edits for the document or the given selection.
///
/// # Errors
/// Returns an error for unsupported input, invalid selections, or invalid indentation.
pub fn document_edits(sql: &str, engine: Engine, indentation: &str, selection: Option<Range<usize>>) -> Result<Vec<FormatEdit>, &'static str> {
    document_edits_for(sql, engine, indentation, selection.as_ref().map(std::slice::from_ref))
}

/// Return ordered whitespace-only edits contained by the given nonoverlapping selections.
///
/// # Errors
/// Returns an error for unsupported input, invalid selections, or invalid indentation.
pub fn selection_edits(sql: &str, engine: Engine, indentation: &str, selections: &[Range<usize>]) -> Result<Vec<FormatEdit>, &'static str> {
    document_edits_for(sql, engine, indentation, Some(selections))
}

fn document_edits_for(sql: &str, engine: Engine, indentation: &str, selections: Option<&[Range<usize>]>) -> Result<Vec<FormatEdit>, &'static str> {
    if sql.len() > DOCUMENT_LIMIT {
        return Err("Format SQL documents up to 128 KiB.");
    }
    if sql.chars().any(|ch| ch.is_control() && !matches!(ch, '\n' | '\r' | '\t')) {
        return Err("The SQL document contains unsupported control characters.");
    }
    if indentation.len() > 16 || !indentation.bytes().all(|byte| matches!(byte, b' ' | b'\t')) {
        return Err("Indentation must use at most 16 spaces or tabs.");
    }
    if let Some(selections) = selections {
        if selections.iter().any(|range| range.start > range.end || !sql.is_char_boundary(range.start) || !sql.is_char_boundary(range.end)) {
            return Err("A selection is outside the SQL document or splits a character.");
        }
        if selections.windows(2).any(|pair| pair[0].end > pair[1].start) {
            return Err("SQL selections must be ordered and nonoverlapping.");
        }
        if selections.iter().all(Range::is_empty) {
            return Ok(Vec::new());
        }
    }
    let tokens = tokenize(sql, engine)?;
    let edits = plan_edits(sql, engine, &tokens, indentation, selections)?;
    if !edits.is_empty() {
        verify_tokens(&apply_edits(sql, &edits), engine, &tokens)?;
    }
    Ok(edits)
}

fn apply_edits(sql: &str, edits: &[FormatEdit]) -> String {
    let mut output = String::with_capacity(sql.len());
    let mut copied = 0;
    for edit in edits {
        output.push_str(&sql[copied..edit.range.start]);
        output.push_str(&edit.replacement);
        copied = edit.range.end;
    }
    output.push_str(&sql[copied..]);
    output
}

fn verify_tokens(output: &str, engine: Engine, original: &[Token<'_>]) -> Result<(), &'static str> {
    let formatted = tokenize(output, engine).map_err(|_| TOKEN_BOUNDARIES)?;
    if !formatted.iter().map(|token| (token.kind, token.text)).eq(original.iter().map(|token| (token.kind, token.text))) {
        return Err(TOKEN_BOUNDARIES);
    }
    Ok(())
}

struct SelectionCursor<'a>(&'a [Range<usize>]);

impl<'a> SelectionCursor<'a> {
    fn at_or_after(&mut self, offset: usize) -> Option<&'a Range<usize>> {
        while let Some((first, rest)) = self.0.split_first() {
            if !first.is_empty() && offset < first.end {
                return Some(first);
            }
            self.0 = rest;
        }
        None
    }
}

fn statement_end(tokens: &[Token<'_>], start: usize, engine: Engine) -> usize {
    let mut head = tokens[start..].iter().filter(|token| token.kind != Kind::Comment);
    let first = head.next();
    let create = first.is_some_and(|token| word(token, "CREATE"));
    let sqlite_trigger =
        create && engine == Engine::Sqlite && head.find(|token| !word(token, "TEMP") && !word(token, "TEMPORARY")).is_some_and(|token| word(token, "TRIGGER"));
    if engine == Engine::Mysql
        && first.is_some_and(|token| word(token, "BEGIN"))
        && head.next().is_some_and(|token| word(token, "NOT"))
        && head.next().is_some_and(|token| word(token, "ATOMIC"))
    {
        return tokens.len();
    }
    let mut depth = 0;
    for (index, token) in tokens.iter().enumerate().skip(start) {
        match token.kind {
            Kind::Open => depth += 1,
            Kind::Close => depth -= 1,
            Kind::Semicolon if depth == 0 => return index + 1,
            // A CREATE body may use internal semicolons without parentheses.
            // Treat the remaining text as one statement when its boundary is unclear.
            Kind::Word if depth == 0 && create && word(token, "BEGIN") => {
                return if sqlite_trigger { sqlite_trigger_end(tokens, index + 1) } else { tokens.len() };
            }
            _ => {}
        }
    }
    tokens.len()
}

fn sqlite_trigger_end(tokens: &[Token<'_>], body: usize) -> usize {
    let mut depth = 0;
    let mut after_statement = false;
    let mut significant = tokens.iter().enumerate().skip(body).filter(|(_, token)| token.kind != Kind::Comment);
    while let Some((_, token)) = significant.next() {
        if depth == 0 && after_statement && word(token, "END") {
            return significant.next().filter(|(_, next)| next.kind == Kind::Semicolon).map_or(tokens.len(), |(index, _)| index + 1);
        }
        match token.kind {
            Kind::Open => depth += 1,
            Kind::Close => depth -= 1,
            _ => {}
        }
        after_statement = depth == 0 && token.kind == Kind::Semicolon;
    }
    tokens.len()
}

fn plan_edits(
    sql: &str,
    engine: Engine,
    tokens: &[Token<'_>],
    indentation: &str,
    selections: Option<&[Range<usize>]>,
) -> Result<Vec<FormatEdit>, &'static str> {
    let mut edits = Vec::new();
    let mut statement_selections = selections.map(SelectionCursor);
    let mut edit_selections = selections.map(SelectionCursor);
    let mut end = 0;
    let mut selected_statement = true;
    let mut newlines = sql.match_indices('\n').map(|(at, _)| at).peekable();
    let first_newline = newlines.peek().copied();
    let mut previous_newline = None;
    let mut depth = 0usize;
    let mut statement = None;
    let mut main = None;
    let mut select_list = false;
    let mut has_required_clause = false;
    let mut last = None;
    let mut unfinished = false;
    let mut after = None;
    for (index, token) in tokens.iter().enumerate() {
        if index == end
            && let Some(selections) = &mut statement_selections
        {
            end = statement_end(tokens, index, engine);
            let mut significant = tokens[index..end].iter().filter(|token| token.kind != Kind::Comment);
            selected_statement = significant.next().is_some_and(|first| {
                let last = significant.next_back().unwrap_or(first);
                selections.at_or_after(first.start).is_some_and(|selected| selected.start < last.start + last.text.len())
            });
        }
        if !selected_statement {
            after = (index + 1 == end && token.kind == Kind::Semicolon).then_some(Break::Statement);
            continue;
        }
        let pending = after.take();
        if token.kind == Kind::Comment {
            continue;
        }
        let previous = index.checked_sub(1).map(|index| &tokens[index]);
        let mut layout = pending;
        let mut starts_required_clause = false;
        match token.kind {
            Kind::Semicolon => {
                if depth != 0 {
                    return Err(INCOMPLETE);
                }
                finish(statement, main, has_required_clause, unfinished)?;
                statement = None;
                main = None;
                select_list = false;
                has_required_clause = false;
                last = None;
                unfinished = false;
                after = Some(Break::Statement);
                continue;
            }
            Kind::Close => {
                if last.is_some_and(|token: &Token<'_>| token.kind == Kind::Comma) {
                    return Err(INCOMPLETE);
                }
                depth = depth.checked_sub(1).ok_or(INCOMPLETE)?;
            }
            _ if statement.is_none() => {
                let head = Head::of(token).ok_or(UNSUPPORTED)?;
                statement = Some(head);
                main = (head != Head::With).then_some(head);
                select_list = head == Head::Select;
            }
            Kind::Comma if depth == 0 && select_list => after = Some(Break::Item),
            Kind::Word if depth == 0 => {
                let head = Head::of(token);
                if main.is_none() && head.is_some_and(|head| head != Head::With) && last.is_some_and(|token| token.kind == Kind::Close) {
                    main = head;
                    select_list = head == Some(Head::Select);
                    layout = Some(Break::Clause);
                } else if main.is_some() {
                    let prev_is = |keyword| previous.is_some_and(|token| word(token, keyword));
                    let starts_select = head == Some(Head::Select)
                        && (main == Some(Head::Insert)
                            || prev_is("UNION")
                            || prev_is("INTERSECT")
                            || prev_is("EXCEPT")
                            || prev_is("ALL")
                            || prev_is("DISTINCT"));
                    if starts_select {
                        has_required_clause = true;
                        select_list = true;
                        if main == Some(Head::Insert) {
                            layout = Some(Break::Clause);
                        }
                    } else if clause(tokens, index, main, has_required_clause) {
                        let delete_from_block = main == Some(Head::Delete) && word(token, "FROM") && prev_is("DELETE");
                        let default_values = main == Some(Head::Insert) && word(token, "VALUES") && prev_is("DEFAULT");
                        if !delete_from_block && !default_values {
                            layout = Some(Break::Clause);
                        }
                        select_list = false;
                        starts_required_clause = !has_required_clause
                            && match main {
                                Some(Head::Update) => word(token, "SET"),
                                Some(Head::Delete) => word(token, "FROM"),
                                Some(Head::Insert) => word(token, "SET") || word(token, "VALUES") || word(token, "VALUE"),
                                _ => false,
                            };
                        has_required_clause |= starts_required_clause;
                    }
                }
            }
            Kind::Open => depth += 1,
            _ => {}
        }
        if let Some(layout) = layout
            && let Some(previous) = previous
            && previous.kind != Kind::Comment
        {
            let start = previous.start + previous.text.len();
            let gap = &sql[start..token.start];
            if gap.bytes().all(|byte| matches!(byte, b' ' | b'\t')) && (!gap.is_empty() || !matches!(layout, Break::Clause)) {
                let indent = if matches!(layout, Break::Item) { indentation } else { "" };
                // A shared whitespace suffix can stay in the source document.
                let shared = gap.bytes().rev().zip(indent.bytes().rev()).take_while(|(lhs, rhs)| lhs == rhs).count();
                let range = start..token.start - shared;
                if edit_selections.as_mut().is_none_or(|selections| {
                    selections.at_or_after(range.start).is_some_and(|selected| selected.start <= range.start && range.end <= selected.end)
                }) {
                    while newlines.peek().is_some_and(|&at| at < start) {
                        previous_newline = newlines.next();
                    }
                    let newline = line_ending(sql, previous_newline.or(first_newline));
                    let mut replacement = String::with_capacity(newline.len() + indent.len() - shared);
                    replacement.push_str(newline);
                    replacement.push_str(&indent[..indent.len() - shared]);
                    edits.push(FormatEdit { range, replacement });
                }
            }
        }
        let optional_insert_values = word(token, "VALUES") && last.is_some_and(|token| word(token, "DEFAULT"));
        unfinished = !optional_insert_values && (starts_required_clause || incomplete_tail(token, last));
        last = Some(token);
    }
    if depth != 0 {
        return Err(INCOMPLETE);
    }
    finish(statement, main, has_required_clause, unfinished)?;
    Ok(edits)
}

fn finish(statement: Option<Head>, main: Option<Head>, has_required_clause: bool, unfinished: bool) -> Result<(), &'static str> {
    if statement.is_none() {
        return Ok(());
    }
    if main.is_none() || unfinished || (matches!(main, Some(Head::Update | Head::Delete | Head::Insert)) && !has_required_clause) {
        return Err(INCOMPLETE);
    }
    Ok(())
}

fn incomplete_tail(tail: &Token<'_>, previous: Option<&Token<'_>>) -> bool {
    if tail.kind == Kind::Comma || matches!(tail.text, "." | "+" | "-" | "/" | "=" | ">" | "<" | "<>" | "!=" | "<=" | ">=" | "||") {
        return true;
    }
    if previous.is_some_and(|token| token.text == "." || word(token, "AS")) {
        return false;
    }
    if previous.is_none() {
        return Head::of(tail).is_some();
    }
    if word(tail, "BY") {
        return previous.is_some_and(|token| word(token, "GROUP") || word(token, "ORDER"));
    }
    ["SELECT", "FROM", "WHERE", "JOIN", "GROUP", "ORDER", "HAVING", "LIMIT", "OFFSET", "INTO", "ON", "AS", "UNION", "INTERSECT", "EXCEPT"]
        .iter()
        .any(|keyword| word(tail, keyword))
}

fn word(token: &Token<'_>, keyword: &str) -> bool {
    token.kind == Kind::Word && token.text.eq_ignore_ascii_case(keyword)
}

fn clause(tokens: &[Token<'_>], index: usize, main: Option<Head>, has_required_clause: bool) -> bool {
    let token = &tokens[index];
    let previous = index.checked_sub(1).map(|index| &tokens[index]);
    let prev_is = |key| previous.is_some_and(|token| word(token, key));
    let next_is = |key| tokens.get(index + 1).is_some_and(|token| word(token, key));
    if previous.is_some_and(|token| token.text == "." || word(token, "AS")) {
        return false;
    }
    if word(token, "FROM") {
        return !prev_is("DISTINCT");
    }
    if word(token, "GROUP") || word(token, "ORDER") {
        return next_is("BY");
    }
    if word(token, "SET") {
        return !has_required_clause && matches!(main, Some(Head::Insert | Head::Update));
    }
    if word(token, "VALUES") || word(token, "VALUE") {
        return !has_required_clause && main == Some(Head::Insert);
    }
    if word(token, "RETURNING") {
        return matches!(main, Some(Head::Insert | Head::Update | Head::Delete));
    }
    let modifiers = ["LEFT", "RIGHT", "FULL", "INNER", "CROSS", "NATURAL", "OUTER"];
    if word(token, "JOIN") {
        return !modifiers.into_iter().any(prev_is);
    }
    if modifiers.into_iter().any(|modifier| word(token, modifier)) {
        return !modifiers.into_iter().any(prev_is) && (next_is("JOIN") || modifiers.into_iter().any(next_is));
    }
    ["WHERE", "HAVING", "LIMIT", "OFFSET", "FETCH", "UNION", "INTERSECT", "EXCEPT", "WINDOW", "QUALIFY"].into_iter().any(|keyword| word(token, keyword))
}

fn line_ending(sql: &str, newline: Option<usize>) -> &'static str {
    if newline.is_some_and(|at| at > 0 && sql.as_bytes()[at - 1] == b'\r') { "\r\n" } else { "\n" }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn separates_select_items_clauses_and_statements_without_changing_tokens() {
        let input = "select id, amount,coalesce(note, 'a, b') from orders left outer join items on items.id = orders.id where amount > 1 group by id order by id;SELECT 2;";
        let expected = "select id,\n    amount,\n    coalesce(note, 'a, b')\nfrom orders\nleft outer join items on items.id = orders.id\nwhere amount > 1\ngroup by id\norder by id;\nSELECT 2;";
        assert_eq!(format(input, Engine::Postgres).unwrap().as_deref(), Some(expected));
        assert_eq!(format(expected, Engine::Postgres).unwrap(), None);
    }

    #[test]
    fn keeps_cte_bodies_arrays_comments_and_placeholders_intact() {
        let input = "WITH recent AS (SELECT a,b FROM t), other AS (SELECT ARRAY[1,2]) SELECT id, {{term}} FROM recent /* keep , FROM */ WHERE id IS DISTINCT FROM 2;\r\nSELECT x,y FROM other;\nSELECT p,q FROM t;";
        let expected = "WITH recent AS (SELECT a,b FROM t), other AS (SELECT ARRAY[1,2])\r\nSELECT id,\r\n    {{term}}\r\nFROM recent /* keep , FROM */ WHERE id IS DISTINCT FROM 2;\r\nSELECT x,\r\n    y\r\nFROM other;\nSELECT p,\n    q\nFROM t;";
        assert_eq!(format(input, Engine::Postgres).unwrap().as_deref(), Some(expected));
    }

    #[test]
    fn respects_qualified_and_context_sensitive_names_and_insert_default_values() {
        let source = "SELECT set, source.set FROM source ORDER BY source.set; UPDATE source SET set = set; INSERT INTO source DEFAULT VALUES;";
        let expected = "SELECT set,\n    source.set\nFROM source\nORDER BY source.set;\nUPDATE source\nSET set = set;\nINSERT INTO source DEFAULT VALUES;";
        assert_eq!(format(source, Engine::Postgres).unwrap().as_deref(), Some(expected));
        assert_eq!(format("SELECT set", Engine::Postgres).unwrap(), None);
        assert_eq!(format("SELECT 1 AS from", Engine::Postgres).unwrap(), None);
        assert!(format("UPDATE source SET", Engine::Postgres).is_err());
    }

    #[test]
    fn preserves_postgres_literal_continuation_and_mysql_dash_and_hash_comments() {
        let source = "SELECT E'a'\n'b', id FROM source";
        let expected = "SELECT E'a'\n'b',\n    id\nFROM source";
        assert_eq!(format(source, Engine::Postgres).unwrap().as_deref(), Some(expected));
        let source = "SELECT 2--1,7 FROM data # keep\nWHERE id = 1";
        let expected = "SELECT 2--1,\n    7\nFROM data # keep\nWHERE id = 1";
        assert_eq!(format(source, Engine::Mysql).unwrap().as_deref(), Some(expected));
    }

    #[test]
    fn refuses_unclosed_and_unsupported_sql_without_returning_partial_output() {
        for input in [
            "SELECT 1, 2 FROM x; CREATE TABLE t (x INT);",
            "SELECT (1, 2",
            "SELECT 1 FROM",
            "SELECT 1,",
            "SELECT 'unfinished",
            "WITH t AS (SELECT 1)",
            "UPDATE t",
            "DELETE thing",
            "DELIMITER //\nSELECT 1",
        ] {
            assert!(format(input, Engine::Sqlite).is_err(), "{input}");
        }
    }

    #[test]
    fn document_edits_are_minimal_and_confined_to_the_selected_bytes() {
        let source = "SELECT \"🍋\", b FROM t WHERE x = 1;";
        let gap = source.find(", ").unwrap() + 1;
        let from = source.find(" FROM").unwrap();
        let edits = document_edits(source, Engine::Postgres, "  ", Some(gap..from)).unwrap();
        assert_eq!(edits, vec![FormatEdit { range: gap..gap, replacement: "\n ".into() }]);
        assert_eq!(apply_edits(source, &edits), "SELECT \"🍋\",\n  b FROM t WHERE x = 1;");
        for empty in [gap..gap, 0..gap, source.len()..source.len()] {
            assert!(document_edits(source, Engine::Postgres, "\t", Some(empty)).unwrap().is_empty());
        }
        let partial = "SELECT a, b   FROM t";
        let from = partial.find("   FROM").unwrap();
        assert!(document_edits(partial, Engine::Sqlite, "", Some(from + 1..partial.len())).unwrap().is_empty());
        assert!(document_edits(source, Engine::Postgres, "  ", Some(9..source.len())).is_err());
        assert!(document_edits(source, Engine::Postgres, "  ", Some(0..source.len() + 1)).is_err());
        assert!(document_edits(source, Engine::Postgres, "  ", Some(Range { start: 2, end: 1 })).is_err());
    }

    #[test]
    fn document_accepts_large_utf8_input_and_keeps_the_editor_limit() {
        let statement = "SELECT \"🍋\",2 FROM t;";
        let mut source = statement.repeat(DOCUMENT_LIMIT / statement.len());
        source.push_str(&" ".repeat(DOCUMENT_LIMIT - source.len()));
        let edits = document_edits(&source, Engine::Sqlite, "\t", None).unwrap();
        assert_eq!(edits.len(), 3 * (DOCUMENT_LIMIT / statement.len()) - 1);
        assert!(edits.windows(2).all(|pair| pair[0].range.end <= pair[1].range.start));
        assert!(format(&source, Engine::Sqlite).is_err());
        source.push(' ');
        assert!(document_edits(&source, Engine::Sqlite, "\t", None).is_err());
        assert!(document_edits("SELECT '\0';", Engine::Sqlite, "\t", None).is_err());
        assert!(document_edits("SELECT 1;", Engine::Sqlite, "x", None).is_err());
    }

    #[test]
    fn formats_disjoint_statements_around_unselected_migration_ddl() {
        let first = "SELECT a, b FROM first;";
        let ddl = "CREATE TABLE \"🍋\" (a TEXT, b TEXT);";
        let last = "SELECT b,a FROM \"🍋\" WHERE a IS NOT NULL;";
        let source = format!("{first}\r\n{ddl}\r\n{last}");
        let last_start = source.find(last).unwrap();
        let selections = [0..first.len(), last_start..source.len()];
        let edits = selection_edits(&source, Engine::Sqlite, "\t", &selections).unwrap();
        assert_eq!(
            apply_edits(&source, &edits),
            format!("SELECT a,\r\n\tb\r\nFROM first;\r\n{ddl}\r\nSELECT b,\r\n\ta\r\nFROM \"🍋\"\r\nWHERE a IS NOT NULL;")
        );
        assert!(edits.iter().all(|edit| selections.iter().any(|selected| selected.start <= edit.range.start && edit.range.end <= selected.end)));
        assert!(selection_edits(&source, Engine::Sqlite, "\t", &[0..last_start, last_start..source.len()]).is_err());
        assert!(document_edits(&source, Engine::Sqlite, "\t", None).is_err());
    }

    #[test]
    fn validates_selected_statements_and_never_joins_adjacent_ranges_for_one_edit() {
        let source = "SELECT a, b   FROM t; SELECT 1 FROM;";
        let gap = source.find("   FROM").unwrap();
        let separator = source.find(';').unwrap();
        let selections = [gap..gap + 1, gap + 1..gap + 3];
        assert!(selection_edits(source, Engine::Sqlite, "  ", &selections).unwrap().is_empty());
        let first = gap..gap + 3;
        assert_eq!(
            selection_edits(source, Engine::Sqlite, "  ", std::slice::from_ref(&first)).unwrap(),
            vec![FormatEdit { range: first.clone(), replacement: "\n".into() }]
        );
        assert!(selection_edits(source, Engine::Sqlite, "  ", &[first.clone(), separator + 1..source.len()]).is_err());
        assert!(selection_edits(source, Engine::Sqlite, "  ", &[first.clone(), gap + 1..gap + 4]).is_err());
        assert!(selection_edits(source, Engine::Sqlite, "  ", &[separator..separator + 1, first]).is_err());
    }

    #[test]
    fn does_not_mistake_unsupported_compound_body_for_a_standalone_statement() {
        let sql = "SELECT id, name FROM t; CREATE TEMP TRIGGER log AFTER INSERT ON t BEGIN SELECT 1; SELECT a,b FROM t; END; SELECT x,y FROM t;";
        let body = sql.find("SELECT a,b").unwrap();
        let tail = body..sql.len();
        assert!(selection_edits(sql, Engine::Sqlite, "  ", std::slice::from_ref(&tail)).is_err());
        let first = 0..sql.find(';').unwrap();
        assert!(!selection_edits(sql, Engine::Sqlite, "  ", std::slice::from_ref(&first)).unwrap().is_empty());
        let last = sql.find("SELECT x,y").unwrap()..sql.len();
        let edits = selection_edits(sql, Engine::Sqlite, "  ", std::slice::from_ref(&last)).unwrap();
        assert!(apply_edits(sql, &edits).ends_with("SELECT x,\n  y\nFROM t;"));

        let sql = "BEGIN NOT ATOMIC SELECT 1; SELECT a,b FROM t; END;";
        let selection = sql.find("SELECT a,b").unwrap()..sql.len();
        assert!(selection_edits(sql, Engine::Mysql, "", std::slice::from_ref(&selection)).is_err());
    }
}
