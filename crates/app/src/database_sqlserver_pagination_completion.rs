//! Contextual keywords for a native SQL Server SELECT's ordered page.

use std::borrow::Cow;

use super::{Kind, Suggestion, Token, starts_with, suggestion};

const MAX_SORT_KEYS: usize = 5;
const MAX_PAGE_ROWS: u32 = 100_000;

pub(super) struct Scope<'a> {
    pub(super) ordering: &'a [Token],
    pub(super) alias: Option<&'a str>,
    pub(super) columns: &'a [String],
    pub(super) grouped: Option<Group<'a>>,
    pub(super) allows_offset: bool,
}

pub(super) struct Group<'a> {
    pub(super) by: &'a [Token],
    pub(super) keys: &'a [Cow<'a, str>],
    pub(super) outputs: &'a [Cow<'a, str>],
}

/// Return None while the caret is still in the sort list, where catalog completion applies.
pub(super) fn suggestions(scope: Scope<'_>, sql: &str, caret: usize, explicit: bool) -> Option<Vec<Suggestion>> {
    let (tail, sort_end) = order_tail(&scope, sql)?;
    if caret <= sort_end {
        return None;
    }
    if !scope.allows_offset
        || scope.grouped.as_ref().is_some_and(|group| {
            !group.matches_keys(sql, scope.alias) || !group.keys.iter().all(|key| scope.columns.iter().any(|column| column == key.as_ref()))
        })
    {
        return Some(Vec::new());
    }
    Some(keyword_suggestions(tail, sort_end, sql, caret, explicit))
}

fn order_tail<'a>(scope: &Scope<'a>, sql: &str) -> Option<(&'a [Token], usize)> {
    let mut rest = scope.ordering;
    let mut seen = Vec::new();
    loop {
        let alias = if scope.grouped.is_none() { scope.alias } else { None };
        let (name, after) = column(rest, sql, alias)?;
        let allowed = match &scope.grouped {
            Some(group) => group.outputs.contains(&name),
            None => scope.columns.iter().any(|column| column == name.as_ref()),
        };
        if !allowed || seen.contains(&name) || seen.len() == MAX_SORT_KEYS {
            return None;
        }
        seen.push(name);
        rest = match after {
            [direction, tail @ ..] if direction.keyword(sql, "ASC") || direction.keyword(sql, "DESC") => tail,
            _ => after,
        };
        if let [comma, next @ ..] = rest
            && comma.kind == Kind::Comma
        {
            rest = next;
        } else {
            let last = &scope.ordering[scope.ordering.len() - rest.len() - 1];
            return Some((rest, last.span.end));
        }
    }
}

impl Group<'_> {
    fn matches_keys(&self, sql: &str, alias: Option<&str>) -> bool {
        let mut seen = Vec::new();
        for key in self.by.split(|token| token.kind == Kind::Comma) {
            let Some((name, [])) = column(key, sql, alias) else { return false };
            if !self.keys.contains(&name) || seen.contains(&name) {
                return false;
            }
            seen.push(name);
        }
        seen.len() == self.keys.len()
    }
}

fn column<'text, 'tokens>(tokens: &'tokens [Token], sql: &'text str, alias: Option<&str>) -> Option<(Cow<'text, str>, &'tokens [Token])> {
    let [head, tail @ ..] = tokens else { return None };
    let first = head.identifier(sql)?;
    match tail {
        [dot, member, rest @ ..] if dot.kind == Kind::Dot && alias == Some(first.as_ref()) => Some((member.identifier(sql)?, rest)),
        [dot, ..] if dot.kind == Kind::Dot => None,
        _ => Some((first, tail)),
    }
}

fn keyword_suggestions(tail: &[Token], sort_end: usize, sql: &str, caret: usize, explicit: bool) -> Vec<Suggestion> {
    let index = tail.partition_point(|token| token.span.end < caret);
    let before = &tail[..index];
    let (span, prefix) = match tail.get(index) {
        Some(token) if token.kind == Kind::Word && token.span.start <= caret => {
            let prefix = &sql[token.span.start..caret];
            if !prefix.bytes().all(|byte| byte.is_ascii_alphabetic()) {
                return Vec::new();
            }
            (token.span.clone(), prefix)
        }
        None => (caret..caret, ""),
        _ => return Vec::new(),
    };
    let last_end = before.last().map_or(sort_end, |token| token.span.end);
    if prefix.is_empty() && !explicit
        || before.windows(2).any(|pair| pair[0].span.end == pair[1].span.start && pair[1].kind == Kind::Word && sql[pair[0].span.clone()].starts_with("{{"))
    {
        return Vec::new();
    }
    let after = &sql[span.end..];
    let separator = if last_end == span.start { " " } else { "" };
    next_keywords(before, sql)
        .iter()
        .filter(|keyword| starts_with(keyword, prefix))
        .filter_map(|keyword| {
            let add_space = if keyword == &"ONLY" {
                false
            } else if keyword == &"ROWS" {
                after.is_empty()
            } else {
                !after.starts_with(char::is_whitespace)
            };
            let trailing = if add_space { " " } else { "" };
            let insertion = format!("{separator}{keyword}{trailing}");
            suggestion(sql, &span, (*keyword).into(), insertion)
        })
        .collect()
}

fn next_keywords(tokens: &[Token], sql: &str) -> &'static [&'static str] {
    if tokens.is_empty() {
        return &["OFFSET"];
    }
    let [offset, count, rest @ ..] = tokens else { return &[] };
    if !offset.keyword(sql, "OFFSET") || !page_count(count, sql, 0) {
        return &[];
    }
    let rows = |token: &Token| token.keyword(sql, "ROW") || token.keyword(sql, "ROWS");
    match rest {
        [] => &["ROWS"],
        [row] if rows(row) => &["FETCH"],
        [row, fetch] if rows(row) && fetch.keyword(sql, "FETCH") => &["NEXT", "FIRST"],
        [row, fetch, direction, count, suffix @ ..]
            if rows(row) && fetch.keyword(sql, "FETCH") && (direction.keyword(sql, "NEXT") || direction.keyword(sql, "FIRST")) && page_count(count, sql, 1) =>
        {
            match suffix {
                [] => &["ROWS"],
                [row] if rows(row) => &["ONLY"],
                _ => &[],
            }
        }
        _ => &[],
    }
}

fn page_count(token: &Token, sql: &str, minimum: u32) -> bool {
    let text = &sql[token.span.clone()];
    if token.kind == Kind::Word {
        return text.len() <= 6
            && text.bytes().all(|byte| byte.is_ascii_digit())
            && text.parse::<u32>().is_ok_and(|count| (minimum..=MAX_PAGE_ROWS).contains(&count));
    }
    let Some(name) = text.strip_prefix("{{").and_then(|name| name.strip_suffix("}}")) else { return false };
    let mut bytes = name.bytes();
    name.len() <= 64
        && bytes.next().is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

#[cfg(test)]
mod tests {
    use super::super::{PostgresCompletionRelation, suggestions};

    fn complete(draft: &str, explicit: bool) -> Vec<String> {
        let (before, after) = draft.split_once('|').unwrap();
        let sql = format!("{before}{after}");
        let catalog = [PostgresCompletionRelation {
            schema: "fixture".into(),
            name: "events".into(),
            columns: vec!["id".into(), "label".into(), "offset".into()],
            unqualified_visible: false,
        }];
        suggestions(&catalog, &sql, before.len(), explicit)
            .into_iter()
            .map(|item| format!("{}{}{}", &sql[..item.start], item.insertion, &sql[item.end..]))
            .collect()
    }

    #[test]
    fn completes_ordered_sql_server_page_keywords_without_replacing_adjacent_text() {
        let order = "SELECT * FROM fixture.events ORDER BY id";
        for (partial, completed) in [
            (" of|", " OFFSET "),
            (" DESC of|fet 2 ROWS;", " DESC OFFSET 2 ROWS;"),
            (" OFFSET 0 ro|;", " OFFSET 0 ROWS;"),
            (" OFFSET {{skip}} ROW fe|", " OFFSET {{skip}} ROW FETCH "),
            (" OFFSET 0 ROWS FETCH fi| {{take}} ROWS", " OFFSET 0 ROWS FETCH FIRST {{take}} ROWS"),
            (" OFFSET 100000 ROWS FETCH ne|", " OFFSET 100000 ROWS FETCH NEXT "),
            (" OFFSET 10 ROWS FETCH NEXT 100000 ro|", " OFFSET 10 ROWS FETCH NEXT 100000 ROWS "),
            (" OFFSET 10 ROWS FETCH NEXT {{take}} ROWS on|ly;", " OFFSET 10 ROWS FETCH NEXT {{take}} ROWS ONLY;"),
            (", label DESC of|", ", label DESC OFFSET "),
        ] {
            let draft = format!("{order}{partial}");
            assert_eq!(complete(&draft, false), [format!("{order}{completed}")], "{draft}");
        }
        assert!(complete(&format!("{order} |"), false).is_empty());
        assert_eq!(complete(&format!("{order} |"), true), [format!("{order} OFFSET ")]);
        assert_eq!(complete("SELECT * FROM fixture.events ORDER BY offset of|", false), ["SELECT * FROM fixture.events ORDER BY offset OFFSET "]);
        assert_eq!(complete("SELECT * FROM fixture.events ORDER BY [id]of|", false), ["SELECT * FROM fixture.events ORDER BY [id] OFFSET "]);
        assert_eq!(
            complete("SELECT * FROM fixture.events ORDER BY id OFFSET{{skip}}ro|", false),
            ["SELECT * FROM fixture.events ORDER BY id OFFSET{{skip}} ROWS "]
        );
        assert_eq!(
            complete("SELECT a.label, COUNT(*) AS [total rows] FROM fixture.events AS a GROUP BY a.label ORDER BY [total rows] of|", false),
            ["SELECT a.label, COUNT(*) AS [total rows] FROM fixture.events AS a GROUP BY a.label ORDER BY [total rows] OFFSET "]
        );
        assert_eq!(complete("SELECT * FROM fixture.events ORDER BY i|d OFFSET 2 ROWS", false), ["SELECT * FROM fixture.events ORDER BY [id] OFFSET 2 ROWS"]);
        assert_eq!(complete("SELECT * FROM fixture.events ORDER BY id, of|", false), ["SELECT * FROM fixture.events ORDER BY id, [offset]"]);
    }

    #[test]
    fn suppresses_sql_server_page_keywords_outside_valid_positions() {
        for draft in [
            "SELECT TOP 0 id FROM fixture.events ORDER BY id of|",
            "SELECT COUNT(*) AS total FROM fixture.events ORDER BY total of|",
            "SELECT label, COUNT(*) AS total FROM fixture.events GROUP BY id ORDER BY total of|",
            "SELECT * FROM fixture.events OFFSET 0 ro|",
            "SELECT * FROM fixture.events WHERE ORDER BY id of|",
            "SELECT * FROM fixture.events ORDER BY other.id of|",
            "SELECT * FROM fixture.events ORDER BY 1 of|",
            "SELECT * FROM fixture.events ORDER BY id OFFSET 0|",
            "SELECT * FROM fixture.events ORDER BY id OFFSET 100001 ro|",
            "SELECT * FROM fixture.events ORDER BY id OFFSET {{sk|ip}}",
            "SELECT * FROM fixture.events ORDER BY id OFFSET {{skip}}ROWS fe|",
            "SELECT * FROM fixture.events ORDER BY id OFFSET {{1skip}} ro|",
            "SELECT * FROM fixture.events ORDER BY id OFFSET -1 ro|",
            "SELECT * FROM fixture.events ORDER BY id OFFSET 1 ROWS FETCH NEXT 0 ro|",
            "SELECT * FROM fixture.events ORDER BY id OFFSET 1 ROWS FETCH NEXT {{take}} ROWS ONLY, |",
            "SELECT * FROM fixture.events WHERE label = 'ORDER BY id OF|'",
            "SELECT * FROM fixture.events ORDER BY id -- of|",
        ] {
            assert!(complete(draft, true).is_empty(), "{draft}");
        }
    }
}
