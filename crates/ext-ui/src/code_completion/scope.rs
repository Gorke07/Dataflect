//! Local SQL relations and their available projection names.

use std::{cell::Cell, ops::Range};

use super::{Relation, SqlToken, identifier_value, select_expression, visible_relations};

const MAX_TOKENS: usize = 4096;
const MAX_DEPTH: usize = 48;
const MAX_PROJECTION_DEPTH: usize = 16;
const MAX_PROJECTION_WORK: usize = 256;
const MAX_CORRELATED_SCOPES: usize = 8;
const MAX_RELATIONS: usize = 64;
const MAX_COLUMNS: usize = 128;
const MAX_NAME_BYTES: usize = 512;

#[derive(Default)]
pub(super) struct LocalScope {
    pub ctes: Vec<LocalRelation>,
    pub derived: Vec<LocalRelation>,
    pub branch: Option<Range<usize>>,
    pub correlated: Vec<CorrelatedScope>,
}

pub(super) struct CorrelatedScope {
    pub ctes: Vec<LocalRelation>,
    pub derived: Vec<LocalRelation>,
    pub relations: Vec<Relation>,
}

pub(super) struct LocalRelation {
    pub name: String,
    pub insertion: String,
    pub columns: Vec<LocalColumn>,
}

#[derive(Clone)]
pub(super) struct LocalColumn {
    pub name: String,
    pub insertion: String,
}

#[cfg(test)]
pub(super) fn local_scope(tokens: &[SqlToken<'_>], caret: usize) -> LocalScope {
    local_scope_with_catalog(tokens, caret, &|_| Vec::new(), false)
}

pub(super) fn local_scope_with_catalog(
    tokens: &[SqlToken<'_>],
    caret: usize,
    lookup: &dyn Fn(&[LocalColumn]) -> Vec<LocalColumn>,
    qualified: bool,
) -> LocalScope {
    let before = |token: &SqlToken<'_>| token.start < caret;
    let start = tokens.iter().rposition(|token| before(token) && token.text == ";").map_or(0, |index| index + 1);
    let end = tokens.iter().position(|token| !before(token) && token.text == ";").unwrap_or(tokens.len());
    let tokens = &tokens[start..end];
    if tokens.len() > MAX_TOKENS {
        return LocalScope::default();
    }
    let mut closes = vec![None; tokens.len()];
    let mut stack = Vec::new();
    let root = 0..tokens.len();
    let mut scopes = Vec::new();
    for (index, token) in tokens.iter().enumerate() {
        match token.text {
            "(" if stack.len() == MAX_DEPTH => return LocalScope::default(),
            "(" => stack.push(index),
            ")" => {
                if let Some(open) = stack.pop() {
                    closes[open] = Some(index);
                }
            }
            _ => {}
        }
    }
    for (open, token) in tokens.iter().enumerate().take_while(|(_, token)| before(token)) {
        if token.text != "(" {
            continue;
        }
        let close = closes[open].unwrap_or(tokens.len());
        let contains_caret = tokens.get(close).is_none_or(|close| !before(close));
        if contains_caret && tokens.get(open + 1).is_some_and(|&first| starts_query(first)) {
            scopes.push(open + 1..close);
        }
    }

    let query = Query { tokens, closes: &closes, lookup, work: Cell::new(MAX_PROJECTION_WORK) };
    let mut ctes = Vec::new();
    let mut parents = Vec::new();
    let layers = std::iter::once(&root).chain(&scopes);
    for (scope, child) in layers.zip(scopes.iter().map(Some).chain(std::iter::once(None))) {
        query.ctes(scope.clone(), caret, &mut ctes, 0);
        if qualified && let Some(child) = child {
            let opening = tokens[child.start - 1].start;
            let branch = query.branch(scope.clone(), opening);
            if select_expression(&tokens[branch.clone()], opening, false) {
                if parents.len() == MAX_CORRELATED_SCOPES {
                    parents.remove(0);
                }
                parents.push((branch, ctes.clone()));
            } else {
                // CTE bodies and FROM subqueries cannot expose this parent's relations.
                parents.clear();
            }
        }
    }
    let branch = query.branch(scopes.last().unwrap_or(&root).clone(), caret);
    let derived = query.derived(branch.clone(), &ctes);
    let correlated = parents
        .into_iter()
        .rev()
        .map(|(branch, ctes)| CorrelatedScope {
            derived: query.derived(branch.clone(), &ctes),
            ctes: ctes.into_iter().map(ScopedRelation::into_local).collect(),
            relations: visible_relations(&tokens[branch]),
        })
        .collect();
    LocalScope { ctes: ctes.into_iter().map(ScopedRelation::into_local).collect(), derived, branch: Some(start + branch.start..start + branch.end), correlated }
}

struct Query<'a> {
    tokens: &'a [SqlToken<'a>],
    closes: &'a [Option<usize>],
    lookup: &'a dyn Fn(&[LocalColumn]) -> Vec<LocalColumn>,
    work: Cell<usize>,
}

#[derive(Clone, Default)]
struct Projection {
    slots: Vec<Option<LocalColumn>>,
    known_width: bool,
}

impl Projection {
    fn with_aliases(mut self, aliases: Vec<LocalColumn>) -> Self {
        if aliases.is_empty() {
            return self;
        }
        if !self.known_width {
            self.slots.clear();
        }
        let width = self.slots.len().max(aliases.len());
        self.slots.resize(width, None);
        for (slot, alias) in self.slots.iter_mut().zip(aliases) {
            *slot = Some(alias);
        }
        self
    }

    fn append(&mut self, other: Self) {
        self.known_width &= other.known_width && self.slots.len() + other.slots.len() <= MAX_COLUMNS;
        self.slots.extend(other.slots.into_iter().take(MAX_COLUMNS - self.slots.len()));
    }
}

#[derive(Clone)]
struct ScopedRelation {
    identifier: LocalColumn,
    projection: Projection,
}

impl ScopedRelation {
    fn into_local(self) -> LocalRelation {
        LocalRelation { name: self.identifier.name, insertion: self.identifier.insertion, columns: self.projection.slots.into_iter().flatten().collect() }
    }
}

enum SourceKind {
    Named(Vec<LocalColumn>),
    Derived(Range<usize>),
}

struct ProjectionSource {
    kind: SourceKind,
    alias: Option<LocalColumn>,
    columns: Vec<LocalColumn>,
}

impl ProjectionSource {
    fn matches(&self, qualifier: &[LocalColumn]) -> bool {
        if let Some(alias) = &self.alias {
            return matches!(qualifier, [name] if same_identifier(alias, name));
        }
        let SourceKind::Named(path) = &self.kind else { return false };
        let Some(start) = path.len().checked_sub(qualifier.len()) else { return false };
        path[start..].iter().zip(qualifier).all(|(part, wanted)| same_identifier(part, wanted))
    }
}

impl Query<'_> {
    fn take_work(&self) -> bool {
        let remaining = self.work.get();
        self.work.set(remaining.saturating_sub(1));
        remaining != 0
    }

    fn group(&self, index: usize, end: usize) -> Option<Range<usize>> {
        (index < end && self.tokens[index].text == "(").then(|| index + 1..self.closes[index].unwrap_or(end).min(end))
    }

    /// Iterate tokens at this query level, including opening parentheses and excluding their contents.
    fn direct(&self, mut scope: Range<usize>) -> impl Iterator<Item = usize> + '_ {
        std::iter::from_fn(move || {
            let index = scope.next()?;
            if let Some(group) = self.group(index, scope.end) {
                scope.start = (group.end + 1).min(scope.end);
            }
            Some(index)
        })
    }

    fn keyword(&self, index: usize, end: usize, keyword: &str) -> bool {
        index < end && self.tokens[index].keyword(keyword)
    }

    fn branch(&self, scope: Range<usize>, caret: usize) -> Range<usize> {
        let mut branch = scope.clone();
        for index in self.direct(scope) {
            if !["UNION", "INTERSECT", "EXCEPT"].iter().any(|keyword| self.tokens[index].keyword(keyword)) {
                continue;
            }
            if self.tokens[index].start < caret {
                branch.start = index + 1;
            } else {
                branch.end = index;
                break;
            }
        }
        branch
    }

    fn column_list(&self, index: usize, end: usize) -> Option<(Vec<LocalColumn>, usize)> {
        let group = self.group(index, end)?;
        if self.closes[index] != Some(group.end) {
            return None;
        }
        let mut items = self.tokens[group.clone()].split(|token| token.text == ",");
        let mut names = Vec::new();
        for item in items.by_ref().take(MAX_COLUMNS) {
            let [token] = item else { return None };
            names.push(named(*token)?);
        }
        items.next().is_none().then_some((names, group.end + 1))
    }

    fn ctes(&self, scope: Range<usize>, caret: usize, out: &mut Vec<ScopedRelation>, depth: usize) {
        if !self.keyword(scope.start, scope.end, "WITH") {
            return;
        }
        let mut position = scope.start + 1;
        let recursive = self.keyword(position, scope.end, "RECURSIVE");
        position += usize::from(recursive);
        for _ in 0..MAX_RELATIONS {
            let Some(name) = self.tokens.get(position).copied().and_then(named) else { break };
            position += 1;
            let mut columns = Vec::new();
            if self.group(position, scope.end).is_some() {
                let Some((explicit, next)) = self.column_list(position, scope.end) else { break };
                columns = explicit;
                position = next;
            }
            if !self.keyword(position, scope.end, "AS") {
                break;
            }
            position += 1;
            if self.keyword(position, scope.end, "NOT") {
                position += 1;
                if !self.keyword(position, scope.end, "MATERIALIZED") {
                    break;
                }
            }
            if self.keyword(position, scope.end, "MATERIALIZED") {
                position += 1;
            }
            let Some(body) = self.group(position, scope.end) else { break };
            let declaration_complete = self.closes[position] == Some(body.end);
            let after_declaration = declaration_complete && self.tokens[body.end].start < caret;
            let in_body = self.tokens[position].start < caret && self.tokens.get(body.end).is_none_or(|close| close.start >= caret);
            if after_declaration || (recursive && in_body) {
                if recursive {
                    // Seed the name so a recursive reference never falls through to the catalog.
                    set_visible(out, ScopedRelation { identifier: name.clone(), projection: Projection::default().with_aliases(columns.clone()) });
                }
                let projection = self.projection(body.clone(), out, depth + 1).with_aliases(columns);
                set_visible(out, ScopedRelation { identifier: name, projection });
            }
            if !after_declaration {
                break;
            }
            position = body.end + 1;
            if position >= scope.end || self.tokens[position].text != "," {
                break;
            }
            position += 1;
        }
    }

    fn derived(&self, scope: Range<usize>, ctes: &[ScopedRelation]) -> Vec<LocalRelation> {
        let mut result = Vec::new();
        for starter in super::relation_starters(&self.tokens[scope.clone()]) {
            let mut position = scope.start + starter + 1;
            if self.keyword(position, scope.end, "LATERAL") {
                position += 1;
            }
            let Some(body) = self.group(position, scope.end) else { continue };
            if !self.tokens.get(body.start).is_some_and(|&token| starts_query(token)) || self.closes[position] != Some(body.end) {
                continue;
            }
            position = body.end + 1;
            if self.keyword(position, scope.end, "AS") {
                position += 1;
            }
            if position >= scope.end {
                continue;
            }
            let Some(alias) = named(self.tokens[position]) else { continue };
            position += 1;
            let columns = if self.group(position, scope.end).is_some() {
                let Some((columns, _)) = self.column_list(position, scope.end) else { continue };
                columns
            } else {
                Vec::new()
            };
            let projection = self.projection(body, ctes, 0).with_aliases(columns);
            result.push(ScopedRelation { identifier: alias, projection }.into_local());
            if result.len() == MAX_RELATIONS {
                break;
            }
        }
        result
    }

    fn projection(&self, query: Range<usize>, ctes: &[ScopedRelation], depth: usize) -> Projection {
        if depth == MAX_PROJECTION_DEPTH || !self.take_work() {
            return Projection::default();
        }
        let local;
        let ctes = if self.keyword(query.start, query.end, "WITH") {
            local = {
                let mut local = ctes.to_vec();
                self.ctes(query.clone(), usize::MAX, &mut local, depth);
                local
            };
            &local
        } else {
            ctes
        };
        let Some(select) = self.direct(query.clone()).find(|&index| self.tokens[index].keyword("SELECT")) else { return Projection::default() };
        let mut start = select + 1;
        if self.keyword(start, query.end, "ALL") || self.keyword(start, query.end, "DISTINCT") {
            let distinct = self.keyword(start, query.end, "DISTINCT");
            start += 1;
            if distinct && self.keyword(start, query.end, "ON") {
                let Some(group) = self.group(start + 1, query.end) else { return Projection::default() };
                start = group.end + 1;
            }
        }
        let mut projection = Projection { slots: Vec::new(), known_width: true };
        for index in self.direct(start..query.end).chain(std::iter::once(query.end)) {
            let end = index == query.end
                || (ends_projection(self.tokens[index]) && !super::is_distinct_from(self.tokens, index) && !super::follows_dot(self.tokens, index));
            if end || self.tokens[index].text == "," {
                let expression = &self.tokens[start..index];
                if let Some(qualifier) = star_qualifier(expression) {
                    projection.append(self.expand_star(select + 1..query.end, &qualifier, ctes, depth));
                } else if expression.is_empty() {
                    projection.known_width = false;
                } else if projection.slots.len() == MAX_COLUMNS {
                    projection.known_width = false;
                    break;
                } else {
                    projection.slots.push(projection_name(expression));
                }
                start = index + 1;
                if end {
                    break;
                }
            }
        }
        projection
    }

    fn expand_star(&self, scope: Range<usize>, qualifier: &[LocalColumn], ctes: &[ScopedRelation], depth: usize) -> Projection {
        if !self.take_work() {
            return Projection::default();
        }
        let Some(sources) = self.projection_sources(scope) else { return Projection::default() };
        let source = if qualifier.is_empty() {
            match sources.as_slice() {
                [source] => Some(source),
                _ => None,
            }
        } else {
            let mut matches = sources.iter().filter(|source| source.matches(qualifier));
            let first = matches.next();
            if matches.next().is_some() { None } else { first }
        };
        let Some(source) = source else { return Projection::default() };
        let projection = match &source.kind {
            SourceKind::Derived(body) => self.projection(body.clone(), ctes, depth + 1),
            SourceKind::Named(path) => self.named_projection(path, ctes),
        };
        projection.with_aliases(source.columns.clone())
    }

    fn named_projection(&self, path: &[LocalColumn], ctes: &[ScopedRelation]) -> Projection {
        if let [name] = path {
            if let Some(cte) = ctes.iter().rev().find(|cte| same_identifier(&cte.identifier, name)) {
                return cte.projection.clone();
            }
            // Quoted identifiers can still be case-insensitive on some engines.
            if ctes.iter().any(|cte| cte.identifier.name.eq_ignore_ascii_case(&name.name)) {
                return Projection::default();
            }
            if ctes.len() == MAX_RELATIONS {
                return Projection::default();
            }
        }
        // Catalog suggestions are capped and carry no completeness marker.
        let slots = (self.lookup)(path).into_iter().take(MAX_COLUMNS).map(Some).collect();
        Projection { slots, known_width: false }
    }

    fn projection_sources(&self, scope: Range<usize>) -> Option<Vec<ProjectionSource>> {
        let end = self.direct(scope.clone()).find(|&index| ends_from(self.tokens[index]) && !super::follows_dot(self.tokens, index)).unwrap_or(scope.end);
        let mut starters = super::relation_starters(&self.tokens[scope.start..end]).map(|index| index + scope.start);
        let first = starters.next()?;
        if !self.tokens[first].keyword("FROM")
            || self.direct(first + 1..end).any(|index| {
                let token = self.tokens[index];
                (token.keyword("NATURAL") || token.keyword("USING")) && !super::follows_dot(self.tokens, index)
            })
        {
            return None;
        }
        let mut sources = Vec::new();
        for index in std::iter::once(first).chain(starters) {
            if sources.len() == MAX_RELATIONS {
                return None;
            }
            sources.push(self.projection_source(index + 1, end)?);
        }
        Some(sources)
    }

    fn projection_source(&self, mut index: usize, end: usize) -> Option<ProjectionSource> {
        if self.keyword(index, end, "LATERAL") {
            index += 1;
        }
        let kind = if let Some(body) = self.group(index, end) {
            if self.closes[index] != Some(body.end) || !self.tokens.get(body.start).is_some_and(|&first| starts_query(first)) {
                return None;
            }
            index = body.end + 1;
            SourceKind::Derived(body)
        } else {
            let mut names = Vec::new();
            loop {
                if index >= end || names.len() == 3 {
                    return None;
                }
                names.push(named(self.tokens[index])?);
                index += 1;
                if index == end || self.tokens[index].text != "." {
                    break;
                }
                index += 1;
            }
            if self.group(index, end).is_some() {
                return None;
            }
            SourceKind::Named(names)
        };
        let has_as = self.keyword(index, end, "AS");
        index += usize::from(has_as);
        let alias = (index < end).then(|| named(self.tokens[index])).flatten();
        if has_as && alias.is_none() {
            return None;
        }
        index += usize::from(alias.is_some());
        let columns = if alias.is_some() && self.group(index, end).is_some() { self.column_list(index, end)?.0 } else { Vec::new() };
        Some(ProjectionSource { kind, alias, columns })
    }
}

fn set_visible(out: &mut Vec<ScopedRelation>, relation: ScopedRelation) {
    if let Some(existing) = out.iter_mut().find(|item| same_identifier(&item.identifier, &relation.identifier)) {
        *existing = relation;
    } else if out.len() < MAX_RELATIONS {
        out.push(relation);
    }
}

fn same_identifier(left: &LocalColumn, right: &LocalColumn) -> bool {
    match (quoted_identifier(left), quoted_identifier(right)) {
        (false, false) => left.name.eq_ignore_ascii_case(&right.name),
        (true, true) => left.name == right.name,
        (true, false) => left.name == right.name.to_ascii_lowercase(),
        (false, true) => left.name.to_ascii_lowercase() == right.name,
    }
}

fn quoted_identifier(name: &LocalColumn) -> bool {
    name.insertion.starts_with(['"', '`', '['])
}

fn star_qualifier(tokens: &[SqlToken<'_>]) -> Option<Vec<LocalColumn>> {
    let (&last, leading) = tokens.split_last()?;
    if last.text != "*" || !leading.len().is_multiple_of(2) || leading.len() > 6 {
        return None;
    }
    leading.as_chunks::<2>().0.iter().map(|pair| (pair[1].text == ".").then(|| named(pair[0])).flatten()).collect()
}

pub(super) fn ends_from(token: SqlToken<'_>) -> bool {
    ends_projection(token) && !token.keyword("FROM") || token.keyword("RETURNING")
}

fn starts_query(token: SqlToken<'_>) -> bool {
    ["SELECT", "WITH", "VALUES", "TABLE"].iter().any(|keyword| token.keyword(keyword))
}

fn ends_projection(token: SqlToken<'_>) -> bool {
    ["FROM", "INTO", "WHERE", "GROUP", "HAVING", "ORDER", "LIMIT", "OFFSET", "FETCH", "WINDOW", "QUALIFY", "FOR", "UNION", "INTERSECT", "EXCEPT"]
        .iter()
        .any(|keyword| token.keyword(keyword))
}

fn named(token: SqlToken<'_>) -> Option<LocalColumn> {
    if !token.identifier || token.text.len() > MAX_NAME_BYTES {
        return None;
    }
    let start = token.text.chars().next()?;
    let quoted = matches!(start, '"' | '`' | '[');
    if !quoted
        && (!start.is_alphabetic() && start != '_'
            || ends_projection(token)
            || [
                "AS",
                "CASE",
                "WHEN",
                "THEN",
                "ELSE",
                "END",
                "SELECT",
                "WITH",
                "RECURSIVE",
                "VALUES",
                "TABLE",
                "JOIN",
                "ON",
                "USING",
                "LEFT",
                "RIGHT",
                "INNER",
                "OUTER",
                "FULL",
                "NATURAL",
                "CROSS",
                "NULL",
                "TRUE",
                "FALSE",
                "DEFAULT",
                "CURRENT_DATE",
                "CURRENT_TIME",
                "CURRENT_TIMESTAMP",
            ]
            .iter()
            .any(|keyword| token.keyword(keyword)))
    {
        return None;
    }
    let name = identifier_value(token.text)?.into_owned();
    (!name.is_empty() && !name.chars().any(char::is_control)).then(|| LocalColumn { name, insertion: token.text.to_owned() })
}

fn direct_name(tokens: &[SqlToken<'_>]) -> Option<LocalColumn> {
    let (&last, leading) = tokens.split_last()?;
    let (parts, remainder) = leading.as_chunks::<2>();
    if remainder.is_empty() && parts.iter().all(|pair| named(pair[0]).is_some() && pair[1].text == ".") { named(last) } else { None }
}

fn projection_name(tokens: &[SqlToken<'_>]) -> Option<LocalColumn> {
    if let Some(name) = direct_name(tokens) {
        return Some(name);
    }
    let (&alias, value) = tokens.split_last()?;
    let (&last, _) = value.split_last()?;
    if last.keyword("AS") && value.len() > 1 {
        return named(alias);
    }
    if last.start + last.text.len() < alias.start && (direct_name(value).is_some() || single_literal(value) || complete_call(value)) {
        return named(alias);
    }
    None
}

fn single_literal(tokens: &[SqlToken<'_>]) -> bool {
    let [token] = tokens else { return false };
    token.text.starts_with(['\'', '$']) || token.text.parse::<f64>().is_ok() || ["NULL", "TRUE", "FALSE"].iter().any(|keyword| token.keyword(keyword))
}

fn complete_call(tokens: &[SqlToken<'_>]) -> bool {
    let Some(open) = tokens.iter().position(|token| token.text == "(") else { return false };
    if open > 0 && direct_name(&tokens[..open]).is_none() && !(open == 1 && tokens[0].keyword("CAST")) {
        return false;
    }
    let mut depth = 0;
    for (index, token) in tokens.iter().enumerate().skip(open) {
        match token.text {
            "(" => depth += 1,
            ")" => {
                depth -= 1;
                if depth == 0 {
                    return index + 1 == tokens.len();
                }
            }
            _ => {}
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::super::sql_tokens;
    use super::*;

    fn scope(marked: &str) -> LocalScope {
        let caret = marked.find('|').expect("caret marker");
        let text = marked.replace('|', "");
        local_scope(&sql_tokens(&text).0, caret)
    }

    fn columns(relation: &LocalRelation) -> Vec<(&str, &str)> {
        relation.columns.iter().map(|column| (column.name.as_str(), column.insertion.as_str())).collect()
    }

    fn catalog_scope(marked: &str) -> LocalScope {
        let caret = marked.find('|').expect("caret marker");
        let text = marked.replace('|', "");
        local_scope_with_catalog(
            &sql_tokens(&text).0,
            caret,
            &|path| {
                let parts: Vec<_> = path.iter().map(|name| name.insertion.as_str()).collect();
                let names: &[(&str, &str)] = match parts.as_slice() {
                    ["orders"] | ["Sales", r#""order.items""#] => &[("id", r#""id""#), ("Total", r#""Total""#)],
                    ["payments"] => &[("receipt", r#""receipt""#)],
                    _ => &[],
                };
                names.iter().map(|&(name, insertion)| LocalColumn { name: name.into(), insertion: insertion.into() }).collect()
            },
            false,
        )
    }

    #[test]
    fn cte_explicit_names_and_projection_aliases_keep_original_spelling() {
        let found = scope(
            r#"WITH "t""otals"(First, "Amount") AS MATERIALIZED (SELECT id, amount, t.description FROM orders t),
                groups AS (SELECT amount / 2 AS Split, sum(amount) Total, t.id, 1 ignored, a + b, count(*), t.* FROM t)
                SELECT | FROM groups"#,
        );
        assert_eq!((&*found.ctes[0].name, &*found.ctes[0].insertion), ("t\"otals", r#""t""otals""#));
        assert_eq!(columns(&found.ctes[0]), [("First", "First"), ("Amount", r#""Amount""#), ("description", "description")]);
        assert_eq!(columns(&found.ctes[1]), [("Split", "Split"), ("Total", "Total"), ("id", "id"), ("ignored", "ignored")]);
    }

    #[test]
    fn ctes_respect_earlier_definitions_recursion_and_nested_shadowing() {
        let found = scope("WITH earlier(a) AS (VALUES (1)), here(b) AS (SELECT | FROM earlier), later(c) AS (VALUES (3)) SELECT * FROM here");
        assert_eq!(found.ctes.iter().map(|relation| relation.name.as_str()).collect::<Vec<_>>(), ["earlier"]);
        let found = scope("WITH RECURSIVE walk(n) AS (SELECT 1 UNION ALL SELECT | FROM walk), unrelated AS (SELECT 4) SELECT * FROM walk");
        assert_eq!(found.ctes.iter().map(|relation| relation.name.as_str()).collect::<Vec<_>>(), ["walk"]);
        assert_eq!(columns(&found.ctes[0]), [("n", "n")]);
        let found = scope("WITH items(a) AS (VALUES (1)) SELECT (WITH items(b) AS (VALUES (2)) SELECT | FROM items) FROM items");
        assert_eq!(found.ctes.len(), 1);
        assert_eq!(columns(&found.ctes[0]), [("b", "b")]);
        let found = scope("WITH left_cte(a) AS (VALUES (1)) SELECT 1; WITH right_cte(b) AS (VALUES (2)) SELECT | FROM right_cte");
        assert_eq!(found.ctes.iter().map(|relation| relation.name.as_str()).collect::<Vec<_>>(), ["right_cte"]);
    }

    #[test]
    fn derived_relations_are_found_after_the_caret_with_optional_column_aliases() {
        let found = scope(
            r#"SELECT | FROM (SELECT o.id, amount AS "Price", a + b FROM orders o) AS "list"("Key")
                JOIN LATERAL (WITH base AS (SELECT 1 AS x) SELECT DISTINCT ON (a) a, b FROM base) `extra` ON true"#,
        );
        assert_eq!(found.derived.len(), 2);
        assert_eq!((&*found.derived[0].name, &*found.derived[0].insertion), ("list", r#""list""#));
        assert_eq!(columns(&found.derived[0]), [("Key", r#""Key""#), ("Price", r#""Price""#)]);
        assert_eq!((&*found.derived[1].name, &*found.derived[1].insertion), ("extra", "`extra`"));
        assert_eq!(columns(&found.derived[1]), [("a", "a"), ("b", "b")]);
    }

    #[test]
    fn derived_aliases_do_not_leak_across_nested_or_compound_query_scopes() {
        let found = scope("SELECT (SELECT x FROM (SELECT a AS x) sibling), (SELECT | FROM (SELECT b AS y) current) FROM (SELECT z) outer_item");
        assert_eq!(found.derived.iter().map(|relation| relation.name.as_str()).collect::<Vec<_>>(), ["current"]);
        let found = scope("SELECT * FROM (SELECT a) first UNION ALL SELECT | FROM (SELECT b) second");
        assert_eq!(found.derived.iter().map(|relation| relation.name.as_str()).collect::<Vec<_>>(), ["second"]);
        let found = scope("SELECT x IS DISTINCT FROM (SELECT y) AS difference, | FROM (SELECT a) actual");
        assert_eq!(found.derived.iter().map(|relation| relation.name.as_str()).collect::<Vec<_>>(), ["actual"]);
    }

    #[test]
    fn comma_sources_expose_derived_columns_while_later_clauses_stay_out_of_scope() {
        let found = scope(
            r#"SELECT | FROM orders o, (SELECT x AS excluded, y AS kept) AS "Sales"("First"),
               LATERAL (SELECT amount AS total) calc
               WHERE o.id IN (1, 2)
               ORDER BY o.id, (SELECT 1 AS hidden) AS unrelated"#,
        );
        assert_eq!(found.derived.iter().map(|relation| relation.name.as_str()).collect::<Vec<_>>(), ["Sales", "calc"]);
        assert_eq!(columns(&found.derived[0]), [("First", r#""First""#), ("kept", "kept")]);
        assert_eq!(columns(&found.derived[1]), [("total", "total")]);
    }

    #[test]
    fn unknown_expressions_and_wildcards_do_not_invent_columns() {
        let found = scope("SELECT | FROM (SELECT *, a + b, count(*), amount AS actual) unlabeled");
        assert_eq!(columns(&found.derived[0]), [("actual", "actual")]);
        let found = scope("SELECT | FROM (SELECT *, derived) rel(first)");
        assert_eq!(columns(&found.derived[0]), [("first", "first")]);
        let found = scope("WITH data(a, b) AS (VALUES (1, 2)) SELECT | FROM data");
        assert_eq!(columns(&found.ctes[0]), [("a", "a"), ("b", "b")]);
    }

    #[test]
    fn expands_wildcards_from_a_qualified_catalog_source_through_ctes_and_derived_queries() {
        let found = catalog_scope(
            r#"WITH base AS (SELECT * FROM Sales."order.items"),
               middle AS (SELECT b.*, p.receipt FROM base AS b JOIN payments p ON true)
               SELECT | FROM (SELECT copy.* FROM (SELECT * FROM middle) copy) final"#,
        );
        assert_eq!(columns(&found.ctes[0]), [("id", r#""id""#), ("Total", r#""Total""#)]);
        assert_eq!(columns(&found.ctes[1]), [("id", r#""id""#), ("Total", r#""Total""#), ("receipt", "receipt")]);
        assert_eq!(columns(&found.derived[0]), columns(&found.ctes[1]));
    }

    #[test]
    fn expands_only_a_unique_star_source_and_leaves_unsupported_joins_unknown() {
        let found = catalog_scope(
            "WITH one AS (SELECT p.* FROM orders o JOIN payments p ON true),
             many AS (SELECT *, o.id AS known FROM orders o, payments p),
             ambiguous AS (SELECT o.* FROM orders o JOIN payments o ON true),
             natural_join AS (SELECT o.* FROM orders o NATURAL JOIN payments p),
             using_join AS (SELECT p.* FROM orders o JOIN payments p USING (id))
             SELECT | FROM one",
        );
        assert_eq!(columns(&found.ctes[0]), [("receipt", r#""receipt""#)]);
        assert_eq!(columns(&found.ctes[1]), [("known", "known")]);
        assert!(found.ctes[2..].iter().all(|relation| relation.columns.is_empty()));
    }

    #[test]
    fn comma_sources_resolve_unique_cte_stars_without_crossing_compound_queries() {
        let found = scope(
            "WITH orders AS (SELECT 1 AS order_id), payments AS (SELECT 2 AS receipt),
             right_side AS (SELECT p.* FROM orders o, payments p UNION ALL SELECT p.* FROM orders p),
             ambiguous AS (SELECT p.* FROM orders p, payments p)
             SELECT | FROM orders o, (SELECT p.* FROM orders o, payments p) result",
        );
        assert_eq!(columns(&found.ctes[2]), [("receipt", "receipt")]);
        assert!(found.ctes[3].columns.is_empty());
        assert_eq!(columns(&found.derived[0]), [("receipt", "receipt")]);
    }

    #[test]
    fn unknown_catalog_width_never_maps_aliases_but_exact_local_projections_do() {
        let found = catalog_scope(
            "WITH orders AS (SELECT 1 AS local_id, 2 AS local_value),
             known(first) AS (SELECT *, 3 AS tail FROM orders),
             shadowed AS (SELECT * FROM (WITH orders AS (SELECT 4 AS nested) SELECT * FROM orders) nested),
             base AS (SELECT * FROM payments),
             unknown(first) AS (SELECT *, 5 AS tail FROM base)
             SELECT | FROM known",
        );
        assert_eq!(columns(&found.ctes[1]), [("first", "first"), ("local_value", "local_value"), ("tail", "tail")]);
        assert_eq!(columns(&found.ctes[2]), [("nested", "nested")]);
        assert_eq!(columns(&found.ctes[4]), [("first", "first")]);
    }
}
