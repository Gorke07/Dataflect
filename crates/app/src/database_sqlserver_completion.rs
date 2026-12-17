//! Catalog completion for the SQL Server editor's qualified SELECT scope.

use std::{borrow::Cow, ops::Range};

use super::{PostgresCompletionRelation, Suggestion, visible_identifier};

#[path = "database_sqlserver_pagination_completion.rs"]
mod pagination;

const MAX_PREDICATE_DEPTH: usize = 8;
const MAX_COUNT_EXPRESSIONS: usize = 16;
const MAX_GROUP_KEYS: usize = 3;

#[derive(Clone, Copy, Eq, PartialEq)]
enum Kind {
    Word,
    Bracketed,
    UnclosedBracket,
    OpenParen,
    CloseParen,
    Dot,
    Comma,
    Semicolon,
    Other,
}

struct Token {
    kind: Kind,
    span: Range<usize>,
}

impl Token {
    fn keyword(&self, sql: &str, word: &str) -> bool {
        self.kind == Kind::Word && sql[self.span.clone()].eq_ignore_ascii_case(word)
    }

    fn prefix<'a>(&self, sql: &'a str, caret: usize) -> Option<Cow<'a, str>> {
        let text = sql.get(self.span.start..caret.min(self.span.end))?;
        match self.kind {
            Kind::Word => Some(text.into()),
            Kind::Bracketed | Kind::UnclosedBracket => {
                let identifier = text.strip_prefix('[')?;
                let identifier = identifier.strip_suffix(']').unwrap_or(identifier);
                Some(identifier.replace("]]", "]").into())
            }
            _ => None,
        }
    }

    fn is_identifier(&self, sql: &str) -> bool {
        const RESERVED: [&str; 24] = [
            "SELECT", "TOP", "PERCENT", "FROM", "WHERE", "AS", "AND", "OR", "IS", "NOT", "NULL", "LIKE", "IN", "DISTINCT", "GROUP", "HAVING", "ORDER", "BY",
            "ASC", "DESC", "INTO", "EXEC", "EXECUTE", "WITH",
        ];
        match self.kind {
            Kind::Bracketed | Kind::UnclosedBracket => true,
            Kind::Word => {
                let word = &sql[self.span.clone()];
                let mut bytes = word.bytes();
                bytes.next().is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_')
                    && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
                    && !RESERVED.iter().any(|keyword| word.eq_ignore_ascii_case(keyword))
            }
            _ => false,
        }
    }

    fn identifier<'a>(&self, sql: &'a str) -> Option<Cow<'a, str>> {
        if self.kind == Kind::UnclosedBracket || !self.is_identifier(sql) {
            return None;
        }
        let decoded = self.prefix(sql, self.span.end)?;
        (visible_identifier(&decoded) && decoded.encode_utf16().count() <= 128).then_some(decoded)
    }
}

pub(super) fn suggestions(catalog: &[PostgresCompletionRelation], sql: &str, caret: usize, explicit: bool) -> Vec<Suggestion> {
    if !sql.is_char_boundary(caret) || sql.len() > 128 * 1024 || sql.contains('\0') {
        return Vec::new();
    }
    let Some(tokens) = scan(sql) else { return Vec::new() };
    let start = tokens.iter().rposition(|token| token.kind == Kind::Semicolon && token.span.end <= caret).map_or(0, |index| index + 1);
    let tokens = &tokens[start..];
    let end = tokens.iter().position(|token| token.kind == Kind::Semicolon).unwrap_or(tokens.len());
    let tokens = &tokens[..end];
    let Some(select) = tokens.first().filter(|token| token.keyword(sql, "SELECT")) else { return Vec::new() };
    if caret < select.span.end {
        return Vec::new();
    }
    let Some(projection) = projection_start(tokens, sql) else { return Vec::new() };
    if projection > 1 && caret <= tokens[projection - 1].span.end || tokens.get(projection).is_some_and(|token| token.keyword(sql, "DISTINCT")) {
        return Vec::new();
    }
    let from_index = tokens.iter().enumerate().skip(projection).find_map(|(index, token)| token.keyword(sql, "FROM").then_some(index));
    let Some(from_index) = from_index else { return Vec::new() };
    let from = &tokens[from_index];
    let after_from = &tokens[from_index + 1..];
    let path = relation_path(after_from, sql);
    let rest = &after_from[path.len()..];
    let Some((alias, clause)) = relation_alias(rest, sql) else { return Vec::new() };
    if clause.iter().any(|token| token.keyword(sql, "HAVING")) {
        return Vec::new();
    }
    let clause_start = tokens.len() - clause.len();
    let by_clause = |keyword| clause.windows(2).position(|pair| pair[0].keyword(sql, keyword) && pair[1].keyword(sql, "BY")).map(|index| clause_start + index);
    let group = by_clause("GROUP");
    let order = by_clause("ORDER");
    if matches!((group, order), (Some(group), Some(order)) if group > order) {
        return Vec::new();
    }
    let next_clause = group.or(order);
    let predicates = clause.first().filter(|token| token.keyword(sql, "WHERE")).map(|_| clause_start + 1..next_clause.unwrap_or(tokens.len()));
    let contains_parentheses = |tokens: &[Token]| tokens.iter().any(|token| matches!(token.kind, Kind::OpenParen | Kind::CloseParen));
    let aggregates = if contains_parentheses(&tokens[projection..from_index]) {
        let Some(aggregates) = count_projection(&tokens[projection..from_index], sql, projection) else { return Vec::new() };
        Some(aggregates)
    } else {
        None
    };
    if group.is_some() && aggregates.as_ref().is_none_or(|projection| projection.keys.is_empty()) || group.is_none() && order.is_some() && aggregates.is_some()
    {
        return Vec::new();
    }
    let predicate_starts = if let Some(predicates) = &predicates {
        if contains_parentheses(&tokens[from_index..predicates.start]) || contains_parentheses(&tokens[predicates.end..]) {
            return Vec::new();
        }
        let Some(starts) = predicate_column_starts(&tokens[predicates.clone()], sql, next_clause.is_none()) else { return Vec::new() };
        starts
    } else {
        if contains_parentheses(&tokens[from_index..]) {
            return Vec::new();
        }
        Vec::new()
    };
    let path_end = match path.last() {
        None => rest.first().map_or(caret, |token| token.span.start),
        Some(last) if last.kind == Kind::Dot => rest.first().map_or(caret.max(last.span.end), |token| token.span.start),
        Some(last) => last.span.end,
    };
    if caret >= from.span.end && caret <= path_end {
        return tables(catalog, sql, caret, explicit, path);
    }
    let [schema, _, name] = path else { return Vec::new() };
    let Some(schema) = schema.identifier(sql) else { return Vec::new() };
    let Some(name) = name.identifier(sql) else { return Vec::new() };
    let Some(relation) = catalog.iter().find(|table| table.schema == schema && table.name == name) else { return Vec::new() };
    if let Some(order) = order.filter(|&order| caret > tokens[order + 1].span.end) {
        let grouped = group.zip(aggregates.as_ref()).map(|(group, projection)| pagination::Group {
            by: &tokens[group + 2..order],
            keys: &projection.keys,
            outputs: &projection.outputs,
        });
        let scope = pagination::Scope {
            ordering: &tokens[order + 2..],
            alias: alias.as_deref(),
            columns: &relation.columns,
            grouped,
            allows_offset: projection == 1 && predicates.as_ref().is_none_or(|range| !range.is_empty()),
        };
        if let Some(items) = pagination::suggestions(scope, sql, caret, explicit) {
            return items;
        }
    }
    let word = tokens.iter().position(|token| token.span.start <= caret && caret <= token.span.end && token.is_identifier(sql));
    let boundary = word.unwrap_or_else(|| tokens.partition_point(|token| token.span.end <= caret));
    if word.is_some_and(|index| tokens.get(index + 1).is_some_and(|next| next.kind == Kind::Dot)) {
        return Vec::new();
    }
    let start = if boundary > 1 && tokens[boundary - 1].kind == Kind::Dot {
        let qualifier = tokens[boundary - 2].identifier(sql);
        if alias.is_none() || qualifier != alias {
            return Vec::new();
        }
        boundary - 2
    } else {
        boundary
    };
    let wants_predicate = predicates.is_some_and(|range| start.checked_sub(range.start).is_some_and(|position| predicate_starts.contains(&position)));
    let in_projection = projection <= start && start <= from_index;
    let in_group = group.is_some_and(|index| start >= index + 2 && order.is_none_or(|order| start <= order));
    let in_order = order.is_some_and(|index| start >= index + 2);
    let previous = start.checked_sub(1).and_then(|index| tokens.get(index));
    let wants_projection = in_projection
        && aggregates
            .as_ref()
            .map_or_else(|| start == projection || previous.is_some_and(|token| token.kind == Kind::Comma), |projection| projection.inputs.contains(&start))
        && previous.is_none_or(|token| !token.keyword(sql, "DISTINCT") || caret > token.span.end);
    let wants_column =
        wants_projection || wants_predicate || (in_group || in_order) && previous.is_some_and(|token| token.kind == Kind::Comma || token.keyword(sql, "BY"));
    if !wants_column {
        return Vec::new();
    }
    if word.is_none() && tokens.iter().any(|token| token.span.start < caret && caret < token.span.end) {
        return Vec::new();
    }
    let (span, prefix) =
        word.map_or((caret..caret, Cow::Borrowed("")), |index| (tokens[index].span.clone(), tokens[index].prefix(sql, caret).unwrap_or_default()));
    if prefix.is_empty() && !explicit {
        return Vec::new();
    }
    if let Some(aggregates) = aggregates.as_ref().filter(|_| in_group || in_order) {
        if in_order && start != boundary {
            return Vec::new();
        }
        return if in_group { &aggregates.keys } else { &aggregates.outputs }
            .iter()
            .filter(|column| starts_with(column, &prefix) && (!in_group || relation.columns.iter().any(|name| name == column.as_ref())))
            .filter_map(|column| suggestion(sql, &span, column.to_string(), quote(column)))
            .take(12)
            .collect();
    }
    relation
        .columns
        .iter()
        .filter(|column| visible_identifier(column) && starts_with(column, &prefix))
        .filter_map(|column| suggestion(sql, &span, column.clone(), quote(column)))
        .take(12)
        .collect()
}

struct CountProjection<'a> {
    inputs: Vec<usize>,
    keys: Vec<Cow<'a, str>>,
    outputs: Vec<Cow<'a, str>>,
}

fn count_projection<'a>(tokens: &[Token], sql: &'a str, offset: usize) -> Option<CountProjection<'a>> {
    let count_start = tokens.windows(2).position(|pair| count_function(&pair[0], sql) && pair[1].kind == Kind::OpenParen)?;
    let mut projection = CountProjection { inputs: Vec::new(), keys: Vec::new(), outputs: Vec::new() };
    if count_start > 0 {
        let [keys @ .., comma] = &tokens[..count_start] else { return None };
        if comma.kind != Kind::Comma {
            return None;
        }
        let mut position = offset;
        for key in keys.split(|token| token.kind == Kind::Comma) {
            let identifier = match key {
                [name] => name.identifier(sql)?,
                [qualifier, dot, name] if dot.kind == Kind::Dot && qualifier.identifier(sql).is_some() => name.identifier(sql)?,
                _ => return None,
            };
            projection.inputs.push(position);
            projection.keys.push(identifier);
            position += key.len() + 1;
        }
        if projection.keys.len() > MAX_GROUP_KEYS {
            return None;
        }
        projection.outputs.extend(projection.keys.iter().cloned());
    }
    let mut tail = &tokens[count_start..];
    loop {
        let [function, open, operand @ ..] = tail else { return None };
        if !count_function(function, sql) || open.kind != Kind::OpenParen {
            return None;
        }
        let distinct = operand.first().is_some_and(|token| token.keyword(sql, "DISTINCT"));
        let operand = if distinct { &operand[1..] } else { operand };
        let close = operand.iter().position(|token| token.kind == Kind::CloseParen).unwrap_or(operand.len());
        let valid = match &operand[..close] {
            [] => true,
            [name] => name.is_identifier(sql) || !distinct && &sql[name.span.clone()] == "*",
            [qualifier, dot] => qualifier.identifier(sql).is_some() && dot.kind == Kind::Dot,
            [qualifier, dot, name] => qualifier.identifier(sql).is_some() && dot.kind == Kind::Dot && name.is_identifier(sql),
            _ => false,
        };
        if !valid {
            return None;
        }
        projection.inputs.push(offset + tokens.len() - operand.len());
        if projection.inputs.len() > projection.keys.len() + MAX_COUNT_EXPRESSIONS {
            return None;
        }
        let Some(after) = operand.get(close + 1..) else { return Some(projection) };
        let (name, remaining) = match after {
            [keyword, name, remaining @ ..] if keyword.keyword(sql, "AS") => (name.identifier(sql)?, remaining),
            _ => (Cow::Borrowed(if function.keyword(sql, "COUNT") { "count" } else { "count_big" }), after),
        };
        projection.outputs.push(name);
        match remaining {
            [] => return Some(projection),
            [comma, following @ ..] if comma.kind == Kind::Comma => tail = following,
            _ => return None,
        }
    }
}

fn count_function(token: &Token, sql: &str) -> bool {
    token.keyword(sql, "COUNT") || token.keyword(sql, "COUNT_BIG")
}

fn projection_start(tokens: &[Token], sql: &str) -> Option<usize> {
    if !tokens.get(1).is_some_and(|token| token.keyword(sql, "TOP")) {
        return Some(1);
    }
    let (number, projection) = match &tokens[2..] {
        [open, number, close, ..] if open.kind == Kind::OpenParen && close.kind == Kind::CloseParen => (number, 5),
        [number, ..] if number.kind == Kind::Word => (number, 3),
        _ => return None,
    };
    let limit = &sql[number.span.clone()];
    if limit.len() > 6 || !limit.bytes().all(|byte| byte.is_ascii_digit()) || limit.parse::<u32>().ok()? > 100_000 {
        return None;
    }
    if let Some(next) = tokens.get(projection)
        && (next.keyword(sql, "PERCENT") || next.keyword(sql, "WITH") || !matches!(next.kind, Kind::Word | Kind::Bracketed) && &sql[next.span.clone()] != "*")
    {
        return None;
    }
    Some(projection)
}

fn relation_path<'a>(tokens: &'a [Token], sql: &str) -> &'a [Token] {
    let identifier = |token: &Token| token.is_identifier(sql);
    match tokens {
        [first, dot, third, ..] if identifier(first) && dot.kind == Kind::Dot && identifier(third) => &tokens[..3],
        [first, dot, ..] if identifier(first) && dot.kind == Kind::Dot => &tokens[..2],
        [first, ..] if identifier(first) => &tokens[..1],
        _ => &tokens[..0],
    }
}

fn relation_alias<'a, 'b>(tokens: &'b [Token], sql: &'a str) -> Option<(Option<Cow<'a, str>>, &'b [Token])> {
    let (alias, tail) = match tokens {
        [keyword, name, tail @ ..] if keyword.keyword(sql, "AS") => (Some(name.identifier(sql)?), tail),
        _ => (None, tokens),
    };
    match tail {
        [] => Some((alias, tail)),
        [first, ..] if first.keyword(sql, "WHERE") => Some((alias, tail)),
        [first, second, ..] if (first.keyword(sql, "GROUP") || first.keyword(sql, "ORDER")) && second.keyword(sql, "BY") => Some((alias, tail)),
        _ => None,
    }
}

fn predicate_connector(token: &Token, sql: &str) -> bool {
    token.keyword(sql, "AND") || token.keyword(sql, "OR")
}

fn after_in(tokens: &[Token], open: usize, sql: &str) -> bool {
    open.checked_sub(1).is_some_and(|index| tokens[index].keyword(sql, "IN"))
}

fn predicate_column_starts(tokens: &[Token], sql: &str, allow_unclosed: bool) -> Option<Vec<usize>> {
    let mut depth = 0;
    let mut starts_predicate = true;
    let mut membership = false;
    let mut range_needs_and = false;
    let mut starts = vec![0];
    for (index, token) in tokens.iter().enumerate() {
        if membership {
            if token.kind == Kind::CloseParen {
                membership = false;
            } else if token.kind == Kind::OpenParen || token.keyword(sql, "SELECT") || predicate_connector(token, sql) {
                return None;
            }
            continue;
        }
        match token.kind {
            Kind::OpenParen if !starts_predicate && after_in(tokens, index, sql) => membership = true,
            Kind::OpenParen if starts_predicate && depth < MAX_PREDICATE_DEPTH => {
                depth += 1;
                starts.push(index + 1);
            }
            Kind::CloseParen if depth > 0 => {
                depth -= 1;
                starts_predicate = false;
                range_needs_and = false;
            }
            Kind::OpenParen | Kind::CloseParen => return None,
            _ if !starts_predicate && token.keyword(sql, "BETWEEN") && tokens[..index].last().is_some_and(|previous| previous.kind != Kind::Dot) => {
                range_needs_and = true;
                starts_predicate = false;
            }
            _ if range_needs_and && token.keyword(sql, "AND") => {
                range_needs_and = false;
                starts_predicate = false;
            }
            _ => {
                starts_predicate = predicate_connector(token, sql);
                if starts_predicate {
                    range_needs_and = false;
                    starts.push(index + 1);
                }
            }
        }
    }
    (depth == 0 && !membership || allow_unclosed).then_some(starts)
}

fn tables(catalog: &[PostgresCompletionRelation], sql: &str, caret: usize, explicit: bool, path: &[Token]) -> Vec<Suggestion> {
    let span = path.first().map_or(caret, |first| first.span.start.min(caret))..path.last().map_or(caret, |last| last.span.end);
    let first = path.first().and_then(|token| token.prefix(sql, caret)).unwrap_or_default();
    let table = path.get(2).and_then(|token| token.prefix(sql, caret)).unwrap_or_default();
    if first.is_empty() && !explicit {
        return Vec::new();
    }
    catalog
        .iter()
        .filter(|entry| visible_identifier(&entry.schema) && visible_identifier(&entry.name))
        .filter(|entry| {
            if path.get(1).is_some_and(|dot| dot.span.end <= caret) {
                entry.schema.eq_ignore_ascii_case(&first) && starts_with(&entry.name, &table)
            } else {
                starts_with(&entry.schema, &first) || starts_with(&entry.name, &first)
            }
        })
        .filter_map(|entry| suggestion(sql, &span, format!("{}.{}", entry.schema, entry.name), format!("{}.{}", quote(&entry.schema), quote(&entry.name))))
        .take(12)
        .collect()
}

fn starts_with(value: &str, prefix: &str) -> bool {
    value.get(..prefix.len()).is_some_and(|value| value.eq_ignore_ascii_case(prefix))
}

fn suggestion(sql: &str, span: &Range<usize>, label: String, insertion: String) -> Option<Suggestion> {
    (sql.get(span.clone())? != insertion).then_some(Suggestion { start: span.start, end: span.end, label, insertion })
}

fn quote(identifier: &str) -> String {
    format!("[{}]", identifier.replace(']', "]]"))
}

fn scan(sql: &str) -> Option<Vec<Token>> {
    let bytes = sql.as_bytes();
    let mut tokens = Vec::new();
    let mut cursor = 0;
    while let Some(&byte) = bytes.get(cursor) {
        let start = cursor;
        cursor += 1;
        let kind = match byte {
            b' ' | b'\t' | b'\n' | b'\r' => continue,
            b'-' if bytes.get(cursor) == Some(&b'-') => return None,
            b'/' if bytes.get(cursor) == Some(&b'*') => return None,
            b'[' | b'\'' | b'"' => {
                let closing = if byte == b'[' { b']' } else { byte };
                let mut closed = false;
                while let Some(&next) = bytes.get(cursor) {
                    cursor += 1;
                    if next == closing {
                        if bytes.get(cursor) != Some(&closing) {
                            closed = true;
                            break;
                        }
                        cursor += 1;
                    }
                }
                match (byte, closed) {
                    (b'[', true) => Kind::Bracketed,
                    (b'[', false) => Kind::UnclosedBracket,
                    _ => Kind::Other,
                }
            }
            b'.' => Kind::Dot,
            b'(' => Kind::OpenParen,
            b')' => Kind::CloseParen,
            b',' => Kind::Comma,
            b';' => Kind::Semicolon,
            b'{' if bytes.get(cursor) == Some(&b'{') => {
                cursor += 1;
                cursor = bytes[cursor..].windows(2).position(|pair| pair == b"}}").map_or(bytes.len(), |end| cursor + end + 2);
                Kind::Other
            }
            byte if byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$' | b'#') => {
                while bytes.get(cursor).is_some_and(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$' | b'#')) {
                    cursor += 1;
                }
                Kind::Word
            }
            _ => {
                cursor = start + sql.get(start..)?.chars().next()?.len_utf8();
                Kind::Other
            }
        };
        tokens.push(Token { kind, span: start..cursor });
    }
    Some(tokens)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sql_server_top_resumes_completion_after_a_valid_limit() {
        let catalog = [PostgresCompletionRelation {
            schema: "fixture".into(),
            name: "events".into(),
            columns: vec!["column".into(), "TOP".into()],
            unqualified_visible: false,
        }];
        for prefix in ["TOP 2", "TOP (2)", "top (\t0\n)", "TOP 000001", "TOP (100000)"] {
            let expression = format!("SELECT {prefix} co");
            let sql = format!("{expression} FROM fixture.events");
            let proposed = suggestions(&catalog, &sql, expression.len(), true);
            assert_eq!(proposed.len(), 1, "{sql}");
            assert_eq!(&sql[proposed[0].start..proposed[0].end], "co");
            assert_eq!(proposed[0].insertion, "[column]");
        }
        let sql = "SELECT TOP (2) [TOP], co FROM fixture.events";
        let proposed = suggestions(&catalog, sql, "SELECT TOP (2) [TOP], co".len(), true);
        assert_eq!(proposed[0].insertion, "[column]");
        let sql = "SELECT TOP (2) * FROM fi";
        assert_eq!(suggestions(&catalog, sql, sql.len(), true)[0].insertion, "[fixture].[events]");
    }

    #[test]
    fn sql_server_top_suppresses_completion_at_unsupported_limits_and_inside_the_limit() {
        let catalog =
            [PostgresCompletionRelation { schema: "fixture".into(), name: "events".into(), columns: vec!["column".into()], unqualified_visible: false }];
        for limit in ["", "()", "+2", "-2", "２", "1.5", "100001", "0000002", "(2+2)", "2+2", "2 PERCENT", "(2) WITH TIES"] {
            let expression = format!("SELECT TOP {limit} co");
            let sql = format!("{expression} FROM fixture.events");
            assert!(suggestions(&catalog, &sql, expression.len(), true).is_empty(), "{sql}");
            assert!(suggestions(&catalog, &sql, sql.len(), true).is_empty(), "{sql}");
        }
        for limit in ["2", "(2)"] {
            let expression = format!("SELECT TOP {limit}");
            let sql = format!("{expression} co FROM fixture.events");
            for caret in "SELECT".len()..=expression.len() {
                assert!(suggestions(&catalog, &sql, caret, true).is_empty(), "{sql} at {caret}");
            }
        }
    }

    #[test]
    fn sql_server_pattern_predicates_offer_columns_and_leave_pattern_values_alone() {
        let catalog =
            [PostgresCompletionRelation { schema: "fixture".into(), name: "events".into(), columns: vec!["label".into()], unqualified_visible: false }];
        for expression in [
            "SELECT * FROM [fixture].[events] WHERE la| LIKE N'%FROM [label] AND _%'",
            "SELECT * FROM [fixture].[events] WHERE [label] LIKE N'%FROM [label] AND _%' AND la| NOT LIKE {{pattern}}",
        ] {
            let (before, after) = expression.split_once('|').unwrap();
            let sql = format!("{before}{after}");
            let proposed = suggestions(&catalog, &sql, before.len(), true);
            assert_eq!(proposed.len(), 1, "{expression}");
            assert_eq!(&sql[proposed[0].start..proposed[0].end], "la");
            assert_eq!(proposed[0].insertion, "[label]");
        }
        for expression in [
            "SELECT * FROM [fixture].[events] WHERE [label] LIKE N'%AND la|%'",
            "SELECT * FROM [fixture].[events] WHERE [label] NOT LIKE {{la|bel}}",
            "SELECT * FROM [fixture].[events] WHERE [label] NOT LIKE |",
        ] {
            let (before, after) = expression.split_once('|').unwrap();
            assert!(suggestions(&catalog, &format!("{before}{after}"), before.len(), true).is_empty(), "{expression}");
        }
    }

    #[test]
    fn sql_server_completion_keeps_qualified_bracket_names_and_exact_ranges() {
        let catalog =
            [PostgresCompletionRelation { schema: "sales.eu".into(), name: "order]lines".into(), columns: vec!["p]rice".into()], unqualified_visible: false }];
        let partial = "SELECT * FROM [sales.eu].ord";
        let table = suggestions(&catalog, partial, partial.len(), true);
        assert_eq!(table.len(), 1);
        assert_eq!(&partial[table[0].start..table[0].end], "[sales.eu].ord");
        assert_eq!(table[0].insertion, "[sales.eu].[order]]lines]");

        let partial = "SELECT p FROM [sales.eu].[order]]lines]";
        let column = suggestions(&catalog, partial, "SELECT p".len(), true);
        assert_eq!(column.len(), 1);
        assert_eq!(&partial[column[0].start..column[0].end], "p");
        assert_eq!(column[0].insertion, "[p]]rice]");
        let inside_literal = "SELECT * FROM [sales.eu].[order]]lines] WHERE [p]]rice] = 'FROM sale'";
        assert!(suggestions(&catalog, inside_literal, inside_literal.len() - 1, true).is_empty());
    }

    #[test]
    fn sql_server_alias_completion_replaces_only_the_column_in_supported_positions() {
        let catalog =
            [PostgresCompletionRelation { schema: "fixture".into(), name: "events".into(), columns: vec!["label".into()], unqualified_visible: false }];
        for (draft, replaced) in [
            ("SELECT e.la|b FROM fixture.events AS e", "lab"),
            ("SELECT TOP (2) e.la| FROM fixture.events AS [e]", "la"),
            ("SELECT [WHERE].la| FROM fixture.events AS [WHERE]", "la"),
            ("SELECT la| FROM fixture.events AS e", "la"),
            ("SELECT * FROM fixture.events AS e WHERE e.la| LIKE N'test%'", "la"),
            ("SELECT * FROM fixture.events AS e WHERE e.label IS NOT NULL AND e.la| = {{value}}", "la"),
            ("SELECT * FROM fixture.events AS e ORDER BY e.|", ""),
            ("SELECT * FROM fixture.events AS e ORDER BY e.label, [e].[la|] DESC", "[la]"),
        ] {
            let (before, after) = draft.split_once('|').unwrap();
            let sql = format!("{before}{after}");
            let proposed = suggestions(&catalog, &sql, before.len(), true);
            assert_eq!(proposed.len(), 1, "{draft}");
            let suggestion = &proposed[0];
            assert_eq!(&sql[suggestion.start..suggestion.end], replaced, "{draft}");
            assert_eq!(suggestion.insertion, "[label]", "{draft}");
        }
    }

    #[test]
    fn sql_server_alias_completion_requires_exact_declared_scope_and_decodes_brackets() {
        let catalog =
            [PostgresCompletionRelation { schema: "fixture".into(), name: "events".into(), columns: vec!["İ]tem".into()], unqualified_visible: false }];
        let prefix = "SELECT [ö]]r].[İ";
        let sql = format!("{prefix}]]te] FROM fixture.events AS [ö]]r]");
        let proposed = suggestions(&catalog, &sql, prefix.len(), true);
        assert_eq!(proposed.len(), 1);
        assert_eq!(&sql[proposed[0].start..proposed[0].end], "[İ]]te]");
        assert_eq!(proposed[0].insertion, "[İ]]tem]");
        assert!(suggestions(&catalog, &sql, prefix.len() - 1, true).is_empty(), "caret lies inside a multibyte code point");
        for draft in [
            "SELECT other.| FROM fixture.events AS ord",
            "SELECT Ord.| FROM fixture.events AS ord",
            "SELECT ord.| FROM fixture.events",
            "SELECT ord.| FROM fixture.events ord",
            "SELECT ord.| FROM fixture.events AS",
            "SELECT ord.| FROM fixture.events AS [ord",
            "SELECT or|d.column FROM fixture.events AS ord",
            "SELECT ord.| FROM fixture.events AS ord JOIN fixture.events AS other ON 1 = 1",
            "SELECT coalesce(1, ord.|) FROM fixture.events AS ord",
            "SELECT * FROM fixture.events AS ord WHERE [label] = N'ord.|'",
        ] {
            let (before, after) = draft.split_once('|').unwrap();
            assert!(suggestions(&catalog, &format!("{before}{after}"), before.len(), true).is_empty(), "{draft}");
        }
    }

    #[test]
    fn sql_server_boolean_completion_tracks_group_boundaries_and_aliases() {
        let catalog =
            [PostgresCompletionRelation { schema: "fixture".into(), name: "events".into(), columns: vec!["label".into()], unqualified_visible: false }];
        for (draft, replacement) in [
            ("SELECT * FROM fixture.events WHERE (|)", ""),
            ("SELECT TOP (2) * FROM fixture.events AS e WHERE ((e.la|", "la"),
            ("SELECT * FROM fixture.events AS e WHERE e.label IS NULL OR (e.la|bel = {{value}})", "label"),
            ("SELECT * FROM fixture.events AS e WHERE (e.label = N'AND ( OR )' OR e.la|) AND e.label IS NOT NULL", "la"),
            ("SELECT * FROM fixture.events AS [OR] WHERE ([OR].label LIKE '%(%)' AND [OR].la| = N'x')", "la"),
            ("SELECT * FROM fixture.events AS e WHERE (e.label IS NULL) OR e.|", ""),
            ("SELECT e.la| FROM fixture.events AS e WHERE (e.label IS NULL OR e.label = N'a')", "la"),
            ("SELECT * FROM fixture.events AS e WHERE (e.label IS NULL OR e.label = N'a') ORDER BY e.la|", "la"),
        ] {
            let (before, after) = draft.split_once('|').unwrap();
            let sql = format!("{before}{after}");
            let proposed = suggestions(&catalog, &sql, before.len(), true);
            assert_eq!(proposed.len(), 1, "{draft}");
            let item = &proposed[0];
            assert_eq!(&sql[item.start..item.end], replacement, "{draft}");
            assert_eq!(item.insertion, "[label]", "{draft}");
        }

        let prefix = "SELECT * FROM fixture.events WHERE ";
        for depth in [MAX_PREDICATE_DEPTH, MAX_PREDICATE_DEPTH + 1] {
            let sql = format!("{prefix}{}la", "(".repeat(depth));
            assert_eq!(suggestions(&catalog, &sql, sql.len(), false).len(), usize::from(depth == MAX_PREDICATE_DEPTH), "{sql}");
        }
    }

    #[test]
    fn sql_server_between_completion_distinguishes_range_endpoints_from_predicates() {
        let catalog = [PostgresCompletionRelation {
            schema: "fixture".into(),
            name: "events".into(),
            columns: vec!["label".into(), "between".into()],
            unqualified_visible: false,
        }];
        for (draft, expected) in [
            ("SELECT * FROM fixture.events WHERE id BETWEEN -5 AND +7 AND la|bel IS NULL", "[label]"),
            ("SELECT * FROM fixture.events AS e WHERE (e.id NOT BETWEEN {{minimum}} AND {{maximum}} OR (e.la|))", "[label]"),
            ("SELECT * FROM fixture.events AS [between] WHERE (([between].id BETWEEN NULL AND 7) AND [between].la|)", "[label]"),
            ("SELECT * FROM fixture.events WHERE calendar_day BETWEEN '2024-01-01' AND '2024-12-31' AND be|", "[between]"),
            ("SELECT * FROM fixture.events WHERE [between] = 1 AND la|", "[label]"),
            ("SELECT * FROM fixture.events WHERE between = 1 AND la|", "[label]"),
            ("SELECT * FROM fixture.events AS e WHERE e.between = 1 AND e.la|", "[label]"),
            ("SELECT label, COUNT(*) FROM fixture.events WHERE id BETWEEN 1 AND 3 GROUP BY la|bel", "[label]"),
        ] {
            let (before, after) = draft.split_once('|').unwrap();
            let sql = format!("{before}{after}");
            let proposals = suggestions(&catalog, &sql, before.len(), true);
            assert_eq!(proposals.iter().map(|item| item.insertion.as_str()).collect::<Vec<_>>(), [expected], "{draft}");
        }
        for draft in [
            "SELECT * FROM fixture.events WHERE id BETWEEN la| AND 7",
            "SELECT * FROM fixture.events WHERE id BETWEEN -5 AND la|bel",
            "SELECT * FROM fixture.events WHERE id BETWEEN -5 AND |",
            "SELECT * FROM fixture.events AS e WHERE (e.id NOT BETWEEN {{minimum}} AND e.la|)",
            "SELECT * FROM fixture.events WHERE calendar_day NOT BETWEEN '2024-01-01' AND '2024-12-|31'",
            "SELECT * FROM fixture.events WHERE id BETWEEN {{mi|nimum}} AND NULL",
            "SELECT * FROM fixture.events WHERE id BETWEEN 1 AND (la|)",
        ] {
            let (before, after) = draft.split_once('|').unwrap();
            assert!(suggestions(&catalog, &format!("{before}{after}"), before.len(), true).is_empty(), "{draft}");
        }
    }

    #[test]
    fn sql_server_count_completion_accepts_catalog_arguments_and_keeps_the_where_scope() {
        let catalog =
            [PostgresCompletionRelation { schema: "fixture".into(), name: "events".into(), columns: vec!["label".into()], unqualified_visible: false }];
        for (draft, replacement) in [
            ("SELECT COUNT(la|) FROM fixture.events", "la"),
            ("SELECT TOP 1 COUNT_BIG(e.la|) AS total FROM fixture.events AS e", "la"),
            ("SELECT COUNT(*) AS total, COUNT(e.[la|]) AS named FROM fixture.events AS e", "[la]"),
            ("SELECT COUNT( |) FROM fixture.events", ""),
            ("SELECT COUNT(*) FROM fixture.events WHERE id IN (1, {{other}}, NULL) AND la| IS NOT NULL", "la"),
            ("SELECT * FROM fixture.events WHERE (id NOT IN (1, NULL) OR la| IS NULL)", "la"),
        ] {
            let (before, after) = draft.split_once('|').unwrap();
            let sql = format!("{before}{after}");
            let proposed = suggestions(&catalog, &sql, before.len(), true);
            assert_eq!(proposed.len(), 1, "{draft}");
            assert_eq!(proposed[0].insertion, "[label]", "{draft}");
            assert_eq!(&sql[proposed[0].start..proposed[0].end], replacement, "{draft}");
        }
        let sql = "SELECT COUNT(*) FROM fi";
        assert_eq!(suggestions(&catalog, sql, sql.len(), true)[0].insertion, "[fixture].[events]");
        for draft in [
            "SELECT COUNT(label + la|) FROM fixture.events",
            "SELECT COUNT(other.la|) FROM fixture.events AS e",
            "SELECT COUNT(la|), label FROM fixture.events",
            "SELECT COUNT(*) AS la| FROM fixture.events",
            "SELECT COUNT(*) FROM fixture.events ORDER BY la|",
            "SELECT * FROM fixture.events WHERE id IN (la|)",
            "SELECT * FROM fixture.events WHERE id IN (1, la|)",
            "SELECT * FROM fixture.events WHERE id IN (SELECT id) OR la| IS NULL",
        ] {
            let (before, after) = draft.split_once('|').unwrap();
            assert!(suggestions(&catalog, &format!("{before}{after}"), before.len(), true).is_empty(), "{draft}");
        }
    }

    #[test]
    fn sql_server_distinct_count_completion_accepts_only_a_catalog_column() {
        let catalog = [PostgresCompletionRelation {
            schema: "fixture".into(),
            name: "events".into(),
            columns: vec!["label".into(), "amount".into(), "DISTINCT".into()],
            unqualified_visible: false,
        }];
        for (draft, available, replacement) in [
            ("SELECT COUNT(DISTINCT la|) FROM fixture.events", "[label]", "la"),
            ("SELECT COUNT_BIG(distinct e.[am|oun]) AS total FROM fixture.events AS e", "[amount]", "[amoun]"),
            ("SELECT TOP (1) e.label, COUNT_BIG(DISTINCT e.am|) AS total FROM fixture.events AS e GROUP BY e.label", "[amount]", "am"),
            ("SELECT label, COUNT(DISTINCT amount) AS total FROM fixture.events GROUP BY label ORDER BY to|", "[total]", "to"),
            ("SELECT COUNT_BIG(DISTINCT |) FROM fixture.events", "[label]", ""),
            ("SELECT COUNT(DISTINCT e.|) FROM fixture.events AS e", "[label]", ""),
            ("SELECT COUNT([DIST|INC]) FROM fixture.events", "[DISTINCT]", "[DISTINC]"),
            ("SELECT COUNT(DISTINCT [DIST|INC]) FROM fixture.events", "[DISTINCT]", "[DISTINC]"),
        ] {
            let (before, after) = draft.split_once('|').unwrap();
            let sql = format!("{before}{after}");
            let proposed = suggestions(&catalog, &sql, before.len(), true);
            let item = proposed.iter().find(|item| item.insertion == available).unwrap_or_else(|| panic!("no {available} completion for {draft}"));
            assert_eq!(&sql[item.start..item.end], replacement, "{draft}");
        }
        for draft in [
            "SELECT COUNT(DISTINCT|) FROM fixture.events",
            "SELECT COUNT(DIST|INCT label) FROM fixture.events",
            "SELECT COUNT(DISTINCT *|) FROM fixture.events",
            "SELECT COUNT_BIG(DISTINCT e.*|) FROM fixture.events AS e",
            "SELECT COUNT(DISTINCT COALESCE(la|, 'x')) FROM fixture.events",
            "SELECT COUNT(DISTINCT label, am|) FROM fixture.events",
            "SELECT COUNT(DISTINCT label + la|) FROM fixture.events",
            "SELECT COUNT(DISTINCT 1|) FROM fixture.events",
            "SELECT COUNT(DISTINCT DISTINCT la|) FROM fixture.events",
            "SELECT COUNT(DISTINCT unknown.la|) FROM fixture.events AS e",
            "SELECT DISTINCT la| FROM fixture.events",
            "SELECT DISTINCT label FROM fi|",
        ] {
            let (before, after) = draft.split_once('|').unwrap();
            assert!(suggestions(&catalog, &format!("{before}{after}"), before.len(), true).is_empty(), "{draft}");
        }
    }

    #[test]
    fn sql_server_boolean_completion_ignores_parentheses_outside_predicate_groups() {
        let catalog =
            [PostgresCompletionRelation { schema: "fixture".into(), name: "events".into(), columns: vec!["label".into()], unqualified_visible: false }];
        for draft in [
            "SELECT COALESCE(la|, 'x') FROM fixture.events",
            "SELECT (la|) FROM fixture.events",
            "SELECT * FROM fixture.events WHERE label = (la|)",
            "SELECT * FROM fixture.events WHERE label LIKE (la|)",
            "SELECT * FROM fixture.events WHERE COALESCE(la|, 'x') IS NULL",
            "SELECT * FROM fixture.events WHERE NOT (la| IS NULL)",
            "SELECT * FROM fixture.events WHERE (label = 1, la|)",
            "SELECT * FROM fixture.events WHERE label = N'OR (la|)'",
            "SELECT * FROM fixture.events WHERE label = {{OR (la|)}}",
            "SELECT * FROM fixture.events WHERE label IS NULL) OR la|",
            "SELECT * FROM fixture.events WHERE (la| IS NULL ORDER BY label",
            "SELECT * FROM fixture.events WHERE label IS NULL ORDER BY (la|)",
            "SELECT * FROM fixture.events AS e WHERE (other.la| IS NULL)",
            "SELECT * FROM fixture.events AS OR WHERE (OR.la| IS NULL)",
        ] {
            let (before, after) = draft.split_once('|').unwrap();
            assert!(suggestions(&catalog, &format!("{before}{after}"), before.len(), true).is_empty(), "{draft}");
        }
    }

    #[test]
    fn sql_server_grouped_count_completion_resolves_keys_and_output_aliases() {
        let catalog = [PostgresCompletionRelation {
            schema: "fixture".into(),
            name: "events".into(),
            columns: vec!["label".into(), "length".into(), "amount".into()],
            unqualified_visible: false,
        }];
        for (draft, expected) in [
            ("SELECT la|, COUNT(*) AS total FROM fixture.events GROUP BY label", "[label]"),
            ("SELECT e.label, COUNT_BIG(e.am|) AS total FROM fixture.events AS e GROUP BY e.label", "[amount]"),
            ("SELECT label, COUNT(*) FROM fixture.events WHERE am| > 1 GROUP BY label", "[amount]"),
            ("SELECT e.label, COUNT(*) AS total FROM fixture.events AS e GROUP BY e.la| ORDER BY total DESC", "[label]"),
            ("SELECT label, COUNT(*) FROM fixture.events GROUP BY | ORDER BY count", "[label]"),
            ("SELECT label, COUNT(*) AS [row total] FROM fixture.events GROUP BY label ORDER BY [row t|]", "[row total]"),
            ("SELECT label, COUNT_BIG(*) FROM fixture.events GROUP BY label ORDER BY count_b|", "[count_big]"),
        ] {
            let (before, after) = draft.split_once('|').unwrap();
            let sql = format!("{before}{after}");
            let proposals = suggestions(&catalog, &sql, before.len(), true);
            assert_eq!(proposals.iter().map(|item| item.insertion.as_str()).collect::<Vec<_>>(), [expected], "{draft}");
        }
        for draft in [
            "SELECT label, COUNT(*) FROM fixture.events GROUP BY am|",
            "SELECT label, COUNT(*) AS total FROM fixture.events AS e GROUP BY label ORDER BY e.to|",
            "SELECT label, COUNT(*) AS total FROM fixture.events GROUP BY label ORDER BY le|",
            "SELECT label, COUNT(*) AS total FROM fixture.events GROUP BY label HAVING COUNT(*) > 1 ORDER BY to|",
            "SELECT COUNT(*) FROM fixture.events GROUP BY la|",
        ] {
            let (before, after) = draft.split_once('|').unwrap();
            assert!(suggestions(&catalog, &format!("{before}{after}"), before.len(), true).is_empty(), "{draft}");
        }
    }

    #[test]
    fn sql_server_table_completion_preserves_following_clauses() {
        let catalog = [
            PostgresCompletionRelation { schema: "fixture".into(), name: "events".into(), columns: vec![], unqualified_visible: false },
            PostgresCompletionRelation { schema: "fixture".into(), name: "where".into(), columns: vec![], unqualified_visible: false },
        ];
        for (draft, expected) in [
            ("SELECT * FROM | WHERE [id] = 1", "SELECT * FROM [fixture].[events] WHERE [id] = 1"),
            ("SELECT * FROM fixture.| ORDER BY [id]", "SELECT * FROM [fixture].[events] ORDER BY [id]"),
            ("SELECT * FROM fixture.e| AS e", "SELECT * FROM [fixture].[events] AS e"),
            ("SELECT * FROM fixture.[whe|re] ORDER BY [id]", "SELECT * FROM [fixture].[where] ORDER BY [id]"),
        ] {
            let (before, after) = draft.split_once('|').unwrap();
            let sql = format!("{before}{after}");
            let proposed = suggestions(&catalog, &sql, before.len(), true);
            let chosen = proposed.first().unwrap_or_else(|| panic!("no table completion for {draft}"));
            assert_eq!(format!("{}{}{}", &sql[..chosen.start], chosen.insertion, &sql[chosen.end..]), expected, "{draft}");
        }
    }
}
