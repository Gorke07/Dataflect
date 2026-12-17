//! Contextual completions for CodeInput and the database extension's SQL documents.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::ops::Range;

use crate::CodeSuggestion;
use ext_manifest::limits::UI_TEXT_LEN;

mod scope;
use scope::{LocalColumn, LocalRelation, LocalScope};

const MAX_VISIBLE: usize = 6;
const DOCUMENT_LIMIT: usize = 128 * 1024;
const MAX_JOIN_SOURCES: usize = 64;

/// Suggestions, SQL catalog lookup, and selection state for one completion surface.
#[derive(Default)]
pub struct CompletionState {
    items: Vec<CodeSuggestion>,
    catalog: BTreeMap<String, Vec<usize>>,
    preferred_relations: BTreeMap<String, Option<String>>,
    double_quote_identifiers: bool,
    backtick_identifiers: bool,
    sql_workspace: bool,
    scope_catalog_columns: bool,
    catalog_resolution: CatalogResolution,
    enabled: bool,
    explicit: bool,
    selected: usize,
    limit: TextLimit,
}

/// The ranked suggestions and UTF-8 byte range they would replace.
pub struct Completion<'a> {
    pub token: Range<usize>,
    pub items: Vec<Cow<'a, CodeSuggestion>>,
    pub selected: usize,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum CatalogResolution {
    #[default]
    Legacy,
    Postgres,
    MySql,
}

#[derive(Clone, Copy, Default)]
enum TextLimit {
    #[default]
    Input,
    Document,
}

impl TextLimit {
    fn units(self, text: &str) -> usize {
        match self {
            Self::Input => text.chars().count(),
            Self::Document => text.len(),
        }
    }

    fn max(self) -> usize {
        match self {
            Self::Input => UI_TEXT_LEN,
            Self::Document => DOCUMENT_LIMIT,
        }
    }
}

struct EditBudget<'a> {
    text: &'a str,
    limit: TextLimit,
    used: usize,
}

#[derive(Clone, Copy)]
struct Replacement<'a> {
    original: &'a str,
    remaining: usize,
    limit: TextLimit,
}

impl<'a> EditBudget<'a> {
    fn for_token(&self, token: &Range<usize>) -> Option<Replacement<'a>> {
        let original = self.text.get(token.clone())?;
        let remaining = self.limit.max().checked_sub(self.used - self.limit.units(original))?;
        Some(Replacement { original, remaining, limit: self.limit })
    }
}

impl Replacement<'_> {
    fn fits(self, insertion: &str) -> bool {
        insertion != self.original && self.limit.units(insertion) <= self.remaining
    }
}

impl CompletionState {
    /// Uses a UTF-8 byte budget for SQL documents up to 128 KiB.
    pub fn for_document() -> Self {
        Self { limit: TextLimit::Document, ..Self::default() }
    }

    /// Overrides identifier quote inference for documents using a known SQL dialect.
    /// Call after `set_items`. With no known dialect, pass `None`.
    pub fn set_document_identifier_quote(&mut self, quote: Option<char>) {
        if matches!(self.limit, TextLimit::Document) {
            self.double_quote_identifiers = quote == Some('"');
            self.backtick_identifiers = quote == Some('`');
        }
    }

    pub fn items(&self) -> &[CodeSuggestion] {
        &self.items
    }

    pub fn is_sql_workspace(&self) -> bool {
        self.sql_workspace
    }

    /// Restricts catalog column suggestions to the query's sources when a source is present.
    pub fn restrict_catalog_columns_to_scope(&mut self) {
        self.scope_catalog_columns = true;
    }

    /// Resolves unqualified PostgreSQL relation names only through explicit
    /// search-path hints, and folds unquoted identifiers to canonical lowercase.
    /// Enable before loading the catalog items.
    pub fn use_postgres_catalog_resolution(&mut self) {
        self.catalog_resolution = CatalogResolution::Postgres;
    }

    /// Resolves native MySQL catalogs using exact names first, then an
    /// unambiguous ASCII case-folded match. Enable before loading catalog items.
    pub fn use_mysql_catalog_resolution(&mut self) {
        self.catalog_resolution = CatalogResolution::MySql;
    }

    pub fn set_items(&mut self, items: &[CodeSuggestion]) {
        self.items = items.to_vec();
        self.backtick_identifiers = self.catalog_uses_quote('`');
        // Mixed catalogs do not establish whether a double-quoted token is an identifier.
        self.double_quote_identifiers = !self.backtick_identifiers && self.catalog_uses_quote('"');
        self.sql_workspace = ["SELECT", "FROM"]
            .into_iter()
            .all(|keyword| items.iter().any(|item| item.label.eq_ignore_ascii_case(keyword) && item.insert_text.eq_ignore_ascii_case(keyword)));
        self.catalog.clear();
        self.preferred_relations.clear();
        for (index, item) in items.iter().enumerate() {
            if let Some((table, _)) = scoped_column(item, self.catalog_resolution) {
                self.catalog.entry(table.into()).or_default().push(index);
            } else if let Some(path) = preferred_relation_hint(item) {
                self.preferred_relations
                    .entry(item.label.clone())
                    .and_modify(|previous| {
                        if previous.as_deref() != Some(path.as_str()) {
                            *previous = None;
                        }
                    })
                    .or_insert(Some(path));
            } else if let [quote @ (b'"' | b'`'), tail @ ..] = item.insert_text.as_bytes()
                && matches!(after_quote(tail, *quote, false), Some([b'.', ..]))
                && quoted_identifier(item.insert_text.as_bytes())
            {
                // Retain a known table even when the bounded catalog has no columns for it.
                self.catalog.entry(item.label.clone()).or_default();
            }
        }
        self.selected = 0;
    }

    pub fn refresh(&mut self) {
        self.enabled = true;
        self.explicit = false;
        self.selected = 0;
    }

    pub fn show(&mut self) {
        self.refresh();
        self.explicit = true;
    }

    pub fn dismiss(&mut self) {
        self.enabled = false;
    }

    pub fn move_selection(&mut self, down: bool, len: usize) {
        if len == 0 {
            return;
        }
        if down {
            self.selected = (self.selected + 1) % len;
        } else {
            self.selected = (self.selected + len - 1) % len;
        }
    }

    pub fn current(&self, text: &str, caret: usize) -> Option<Completion<'_>> {
        if !self.enabled {
            return None;
        }
        self.current_with_mode(text, caret, self.explicit)
    }

    /// Computes suggestions for a caller that owns the popup's visibility and trigger state.
    pub fn current_with_mode(&self, text: &str, caret: usize, explicit: bool) -> Option<Completion<'_>> {
        if self.items.is_empty() || !text.is_char_boundary(caret) || matches!(self.limit, TextLimit::Document) && text.len() > DOCUMENT_LIMIT {
            return None;
        }
        if !explicit && text[..caret].ends_with(' ') {
            return self.current_after_relation_space(text, caret);
        }
        let budget = EditBudget { text, limit: self.limit, used: self.limit.units(text) };
        let (tokens, incomplete) = scan_sql(text, self.double_quote_identifiers, self.catalog_resolution);
        let statement = statement_tokens(&tokens, caret);
        let quoted = quoted_member_at(text, caret, statement, incomplete);
        let token = match &quoted {
            Some(member) => member.token.clone(),
            None => token_at(text, caret, explicit, self.double_quote_identifiers, self.catalog_resolution)?,
        };
        let prefix = &text[token.start..caret];
        let local = scope::local_scope_with_catalog(statement, caret, &|path| self.catalog_columns(path), quoted.is_some() || prefix.contains('.'));
        let branch = local.branch.as_ref().map_or(statement, |branch| &statement[branch.clone()]);
        if let Some(member) = quoted {
            let applicable_quote = if member.quote == '"' { self.double_quote_identifiers } else { self.backtick_identifiers };
            let prefix = decode_quoted_prefix(&text[member.token.start + 1..caret], member.quote)?;
            if !applicable_quote || (!explicit && prefix.is_empty()) {
                return None;
            }
            let (qualifier, start) = qualifier_at(branch, member.dot)?;
            if after_relation_starter(branch, start) {
                return None;
            }
            let relations = visible_relations(branch);
            let replacement = budget.for_token(&member.token)?;
            return self.quoted_members(&local, &relations, &qualifier, &member, &prefix, replacement);
        }
        if let Some(member) = prefix.strip_prefix('.').filter(|member| !member.contains('.'))
            && let Some(schema) = quoted_schema_at(branch, token.start, self.catalog_resolution)
        {
            let end = text[caret..token.end].find('.').map_or(token.end, |offset| caret + offset);
            let table_token = token.start + 1..end;
            let replacement = budget.for_token(&table_token)?;
            return self.schema_tables(&schema, member, replacement, table_token);
        }
        let prefer_objects = after_relation_starter(branch, token.start);
        let relations = if prefer_objects { Vec::new() } else { visible_relations(branch) };
        if !prefer_objects
            && let Some((_, member)) = prefix.rsplit_once('.')
            && let Some((qualifier, _)) = qualifier_at(statement, caret - member.len() - 1)
        {
            let start = caret - member.len();
            let end = text[caret..token.end].find('.').map_or(token.end, |length| caret + length);
            let member_token = start..end;
            let replacement = budget.for_token(&member_token)?;
            let binding = qualified_binding(&local, &relations, &qualifier, self.catalog_resolution).ok()?;
            let catalog_path = match binding {
                Some(Binding::Local(relation)) => {
                    let items = column_suggestions(relation, member, replacement).take(MAX_VISIBLE).map(Cow::Owned).collect();
                    return self.completion(member_token, items);
                }
                Some(Binding::Base(relation)) => &relation.table,
                None if self.catalog_resolution != CatalogResolution::Legacy && (!relations.is_empty() || !local.derived.is_empty()) => return None,
                None => &qualifier,
            };
            if let Some(columns) = self.catalog_indices(catalog_path).ok()? {
                let mut items = Vec::new();
                for &index in columns {
                    let item = &self.items[index];
                    let Some((_, column)) = scoped_column(item, self.catalog_resolution) else { continue };
                    if starts_with(column, member)
                        && replacement.fits(&item.insert_text)
                        && !items.iter().any(|other: &&CodeSuggestion| other.insert_text == item.insert_text)
                    {
                        items.push(item);
                        if items.len() == MAX_VISIBLE {
                            break;
                        }
                    }
                }
                return self.completion(member_token, items.into_iter().map(Cow::Borrowed).collect());
            }
            if binding.is_some() {
                return None;
            }
        }
        let replacement = budget.for_token(&token)?;
        let original = replacement.original;
        let starts = |value| starts_with(value, prefix);
        let preceding = &statement[..statement.partition_point(|previous| previous.start < token.start)];
        let sql_context = self.sql_workspace || has_sql_expression_prefix(preceding);
        let function_context = !prefer_objects
            && !prefix.is_empty()
            && !original.contains('.')
            && preceding.last().is_some_and(|previous| previous.text != "." && !previous.keyword("AS"));
        let needs_open_paren = !text[token.end..].trim_start().starts_with('(');
        let duplicates = if !prefer_objects
            && !prefix.contains('.')
            && preceding.last().is_none_or(|token| !token.keyword("AS"))
            && select_expression(branch, token.start, true)
        {
            self.duplicate_columns(&local, &relations, prefix)
        } else {
            DuplicateColumns::default()
        };
        let mut items: Vec<Cow<'_, CodeSuggestion>> = Vec::with_capacity(MAX_VISIBLE);
        items.extend(duplicates.suggestions(replacement).take(MAX_VISIBLE).map(Cow::Owned));
        if items.len() == MAX_VISIBLE {
            return self.completion(token, items);
        }
        if prefer_objects && !prefix.contains('.') {
            items.extend(
                local
                    .ctes
                    .iter()
                    .filter(|relation| starts(&relation.name) && replacement.fits(&relation.insertion))
                    .take(MAX_VISIBLE)
                    .map(|relation| Cow::Owned(CodeSuggestion { label: relation.name.clone(), insert_text: relation.insertion.clone() })),
            );
        } else if !prefer_objects && !prefix.contains('.') {
            let bound = relations.iter().filter_map(|relation| match relation.table.as_slice() {
                [table] => lookup_cte(&local.ctes, table, self.catalog_resolution).ok().flatten(),
                _ => None,
            });
            for relation in local.derived.iter().chain(bound) {
                for item in column_suggestions(relation, prefix, replacement) {
                    if !duplicates.suppresses(&item.insert_text) && !items.iter().any(|existing| existing.insert_text == item.insert_text) {
                        items.push(Cow::Owned(item));
                        if items.len() == MAX_VISIBLE {
                            return self.completion(token.clone(), items);
                        }
                    }
                }
            }
        }
        if items.len() == MAX_VISIBLE {
            return self.completion(token, items);
        }
        let best_rank = if prefer_objects || !relations.is_empty() { 0 } else { 2 };
        let references = relations.iter().map(|relation| self.catalog_reference(&relation.table, &local)).collect::<Vec<_>>();
        let mut ranked: [Vec<Cow<'_, CodeSuggestion>>; 6] = std::array::from_fn(|_| Vec::new());
        for item in &self.items {
            let column = scoped_column(item, self.catalog_resolution);
            let match_rank = if starts(&item.label) || starts(&item.insert_text) {
                0
            } else if !prefix.contains('.')
                && (self.catalog_resolution != CatalogResolution::Legacy && column.is_some_and(|(_, name)| starts(name))
                    || item.label.rsplit_once('.').is_some_and(|(_, tail)| starts(tail)))
            {
                1
            } else {
                continue;
            };
            let function = (sql_context || self.scope_catalog_columns) && has_function_signature(item);
            if function && (!sql_context || !function_context || !starts(&item.insert_text)) {
                continue;
            }
            let append_paren = function && needs_open_paren;
            if (item.insert_text.starts_with(['"', '`', '[']) && duplicates.suppresses(&item.insert_text))
                || (!append_paren && item.insert_text.eq_ignore_ascii_case(original))
                || self.limit.units(&item.insert_text) + usize::from(append_paren) > replacement.remaining
            {
                continue;
            }
            let rank = match column {
                Some(_) if prefer_objects || prefix.contains('.') => continue,
                Some((table, _)) if !table.contains('.') && local.ctes.iter().any(|cte| cte.name.eq_ignore_ascii_case(table)) => continue,
                Some((table, _)) => {
                    let mut shadowed = false;
                    let direct = references.iter().filter(|reference| catalog_path_matches(reference.path, table, self.catalog_resolution)).any(|reference| {
                        match reference.lookup {
                            CatalogLookup::Legacy => true,
                            CatalogLookup::Preferred(name) if name == table => true,
                            _ => {
                                shadowed = true;
                                false
                            }
                        }
                    });
                    if direct {
                        match_rank
                    } else if shadowed || self.scope_catalog_columns && (!relations.is_empty() || !local.derived.is_empty()) {
                        continue;
                    } else {
                        4 + match_rank
                    }
                }
                None if prefer_objects && quoted_identifier(item.insert_text.as_bytes()) => match_rank,
                None => 2 + match_rank,
            };
            if ranked[rank].len() == MAX_VISIBLE {
                continue;
            }
            let item = if append_paren {
                Cow::Owned(CodeSuggestion { label: item.label.clone(), insert_text: format!("{}(", item.insert_text) })
            } else {
                Cow::Borrowed(item)
            };
            if !ranked[rank].iter().any(|other| other.insert_text == item.insert_text) {
                ranked[rank].push(item);
                if rank == best_rank && ranked[rank].len() == MAX_VISIBLE {
                    break;
                }
            }
        }
        for item in ranked.into_iter().flatten() {
            if !items.iter().any(|other| other.insert_text == item.insert_text) {
                items.push(item);
                if items.len() == MAX_VISIBLE {
                    break;
                }
            }
        }
        self.completion(token, items)
    }

    /// Suggest relations after a space typed after a SQL FROM or JOIN keyword.
    /// This trigger only inserts text into an empty relation position.
    pub fn current_after_relation_space(&self, text: &str, caret: usize) -> Option<Completion<'_>> {
        if self.items.is_empty() || matches!(self.limit, TextLimit::Document) && text.len() > DOCUMENT_LIMIT {
            return None;
        }
        let before = text.get(..caret)?;
        let prior = before.strip_suffix(' ')?;
        if prior.as_bytes().last().is_none_or(u8::is_ascii_whitespace) {
            return None;
        }
        let (tokens, incomplete) = scan_sql(text, self.double_quote_identifiers, self.catalog_resolution);
        if incomplete.is_some_and(|at| at < caret) {
            return None;
        }
        let position = tokens.partition_point(|token| token.start < caret);
        let keyword = tokens.get(position.checked_sub(1)?)?;
        if keyword.start + keyword.text.len() != prior.len() || !(keyword.keyword("FROM") || keyword.keyword("JOIN")) {
            return None;
        }
        if let Some(next) = tokens.get(position) {
            let clear_clause = next.start > caret
                && (scope::ends_from(*next) || ["JOIN", "LEFT", "RIGHT", "INNER", "OUTER", "CROSS", "FULL"].into_iter().any(|word| next.keyword(word)));
            if !matches!(next.text, ";" | ")") && !clear_clause {
                return None;
            }
        } else if incomplete.is_some() {
            return None;
        }
        let statement = statement_tokens(&tokens, caret);
        let local = scope::local_scope_with_catalog(statement, caret, &|path| self.catalog_columns(path), false);
        let branch = local.branch.as_ref().map_or(statement, |branch| &statement[branch.clone()]);
        let prefix = &branch[..branch.partition_point(|token| token.start < caret)];
        if !relation_starters(prefix).last().is_some_and(|index| index + 1 == prefix.len()) {
            return None;
        }
        let token = caret..caret;
        let budget = EditBudget { text, limit: self.limit, used: self.limit.units(text) };
        let replacement = budget.for_token(&token)?;
        let mut items: Vec<Cow<'_, CodeSuggestion>> = local
            .ctes
            .iter()
            .filter(|relation| replacement.fits(&relation.insertion))
            .take(MAX_VISIBLE)
            .map(|relation| Cow::Owned(CodeSuggestion { label: relation.name.clone(), insert_text: relation.insertion.clone() }))
            .collect();
        for item in &self.items {
            if items.len() == MAX_VISIBLE {
                break;
            }
            if relation_suggestion(item) && replacement.fits(&item.insert_text) && !items.iter().any(|found| found.insert_text == item.insert_text) {
                items.push(Cow::Borrowed(item));
            }
        }
        self.completion(token, items)
    }

    fn completion<'a>(&self, token: Range<usize>, items: Vec<Cow<'a, CodeSuggestion>>) -> Option<Completion<'a>> {
        (!items.is_empty()).then(|| Completion { token, selected: self.selected.min(items.len() - 1), items })
    }

    fn catalog_uses_quote(&self, quote: char) -> bool {
        self.items.iter().any(|item| item.insert_text.starts_with(quote) && quoted_identifier(item.insert_text.as_bytes()))
    }

    fn quoted_members(
        &self,
        local: &LocalScope,
        relations: &[Relation],
        qualifier: &[LocalColumn],
        member: &QuotedMember,
        prefix: &str,
        replacement: Replacement<'_>,
    ) -> Option<Completion<'_>> {
        let binding = qualified_binding(local, relations, qualifier, self.catalog_resolution).ok()?;
        let catalog_path = match binding {
            Some(Binding::Local(relation)) => {
                let items = relation.columns.iter().filter_map(|column| {
                    let name = if member.quote == '"' && !column.insertion.starts_with(['"', '`', '[']) {
                        Cow::Owned(column.name.to_ascii_lowercase())
                    } else {
                        Cow::Borrowed(column.name.as_str())
                    };
                    if !self.quoted_member_matches(&name, prefix) {
                        return None;
                    }
                    let quote = member.quote;
                    let doubled = format!("{quote}{quote}");
                    let insertion = format!("{quote}{}{quote}", name.replace(quote, &doubled));
                    replacement
                        .fits(&insertion)
                        .then(|| Cow::Owned(CodeSuggestion { label: format!("{}.{}", relation.name, column.name), insert_text: insertion }))
                });
                return self.completion(member.token.clone(), items.take(MAX_VISIBLE).collect());
            }
            Some(Binding::Base(relation)) => &relation.table,
            None if self.catalog_resolution != CatalogResolution::Legacy && (!relations.is_empty() || !local.derived.is_empty()) => return None,
            None => qualifier,
        };
        let columns = self.catalog_indices(catalog_path).ok()??;
        let mut items: Vec<Cow<'_, CodeSuggestion>> = Vec::with_capacity(MAX_VISIBLE);
        for &index in columns {
            let item = &self.items[index];
            let Some((_, name)) = scoped_column(item, self.catalog_resolution) else { continue };
            if item.insert_text.starts_with(member.quote)
                && self.quoted_member_matches(name, prefix)
                && replacement.fits(&item.insert_text)
                && !items.iter().any(|other| other.insert_text == item.insert_text)
            {
                items.push(Cow::Borrowed(item));
                if items.len() == MAX_VISIBLE {
                    break;
                }
            }
        }
        self.completion(member.token.clone(), items)
    }

    fn quoted_member_matches(&self, name: &str, prefix: &str) -> bool {
        if self.catalog_resolution == CatalogResolution::MySql { starts_with(name, prefix) } else { name.starts_with(prefix) }
    }

    fn schema_tables(&self, schema: &str, prefix: &str, replacement: Replacement<'_>, token: Range<usize>) -> Option<Completion<'_>> {
        let mut items: Vec<Cow<'_, CodeSuggestion>> = Vec::with_capacity(MAX_VISIBLE);
        for item in &self.items {
            let Some((qualified_schema, table)) = split_quoted_relation(&item.insert_text) else { continue };
            if !identifier_value(qualified_schema)
                .is_some_and(|name| if self.catalog_resolution == CatalogResolution::MySql { name.eq_ignore_ascii_case(schema) } else { name == schema })
                || !identifier_value(table).is_some_and(|name| starts_with(&name, prefix))
                || !replacement.fits(table)
                || items.iter().any(|other| other.insert_text == table)
            {
                continue;
            }
            items.push(Cow::Owned(CodeSuggestion { label: item.label.clone(), insert_text: table.into() }));
            if items.len() == MAX_VISIBLE {
                break;
            }
        }
        self.completion(token, items)
    }

    fn catalog_indices(&self, path: &[LocalColumn]) -> Result<Option<&[usize]>, Ambiguous> {
        if let Some(preferred) = self.resolved_catalog_key(path)? {
            // The capped catalog can know a preferred relation without including any of its columns.
            return Ok(Some(self.catalog.get(preferred).map_or(&[], Vec::as_slice)));
        }
        if self.catalog_resolution == CatalogResolution::MySql || self.catalog_resolution == CatalogResolution::Postgres && path.len() == 1 {
            return Ok(None);
        }
        let mut relations = self.catalog.iter().filter(|(name, _)| catalog_path_matches(path, name, self.catalog_resolution));
        let Some((_, columns)) = relations.next() else { return Ok(None) };
        if relations.next().is_some() {
            return Err(Ambiguous);
        }
        Ok(Some(columns))
    }

    fn resolved_catalog_key(&self, path: &[LocalColumn]) -> Result<Option<&str>, Ambiguous> {
        if self.catalog_resolution == CatalogResolution::MySql {
            return unique_binding(self.catalog.keys().filter_map(|name| {
                if !catalog_path_matches(path, name, self.catalog_resolution) {
                    return None;
                }
                let exact = path.iter().rev().zip(name.rsplit('.')).all(|(part, name)| part.name == name);
                Some((exact, name.as_str()))
            }));
        }
        let [table] = path else { return Ok(None) };
        if table.insertion.starts_with(['`', '[']) {
            return Ok(None);
        }
        let alias = if table.insertion.starts_with('"') { Cow::Borrowed(table.name.as_str()) } else { Cow::Owned(table.name.to_ascii_lowercase()) };
        match self.preferred_relations.get(alias.as_ref()) {
            Some(Some(path)) => Ok(Some(path)),
            Some(None) => Err(Ambiguous),
            None => Ok(None),
        }
    }

    fn catalog_reference<'a>(&'a self, path: &'a [LocalColumn], local: &LocalScope) -> CatalogReference<'a> {
        let lookup = if let [table] = path
            && !matches!(lookup_cte(&local.ctes, table, self.catalog_resolution), Ok(None))
        {
            CatalogLookup::Shadowed
        } else {
            match self.resolved_catalog_key(path) {
                Ok(Some(name)) => CatalogLookup::Preferred(name),
                Ok(None)
                    if self.catalog_resolution == CatalogResolution::MySql || self.catalog_resolution == CatalogResolution::Postgres && path.len() == 1 =>
                {
                    CatalogLookup::Shadowed
                }
                Ok(None) => CatalogLookup::Legacy,
                Err(_) => CatalogLookup::Shadowed,
            }
        };
        CatalogReference { path, lookup }
    }

    fn catalog_columns(&self, path: &[LocalColumn]) -> Vec<LocalColumn> {
        let Ok(Some(columns)) = self.catalog_indices(path) else { return Vec::new() };
        columns
            .iter()
            .filter_map(|&index| {
                let item = &self.items[index];
                let (_, name) = scoped_column(item, self.catalog_resolution)?;
                Some(LocalColumn { name: name.into(), insertion: item.insert_text.clone() })
            })
            .collect()
    }

    fn duplicate_columns<'a>(&'a self, local: &'a LocalScope, relations: &'a [Relation], prefix: &str) -> DuplicateColumns<'a> {
        let count = local.derived.len() + relations.len();
        if count == 0 || count > MAX_JOIN_SOURCES || count == 1 && local.derived.is_empty() && local.ctes.is_empty() {
            return DuplicateColumns::default();
        }
        // PostgreSQL catalogs include schema names. SQLite catalog labels
        // omit them and use case-insensitive identifier resolution.
        let exact_quoted_case = !self.backtick_identifiers && self.catalog.keys().any(|name| name.contains('.'));
        let mut result = DuplicateColumns { exact_quoted_case, ..Default::default() };
        for relation in relations {
            let path = relation.alias.as_ref().map(std::slice::from_ref).unwrap_or(&relation.table);
            let source = result.add_source(path.iter().map(|part| (part.name.as_str(), part.insertion.as_str())));
            if let [table] = relation.table.as_slice() {
                match lookup_cte(&local.ctes, table, self.catalog_resolution) {
                    Ok(Some(cte)) => {
                        result.add_local(source, cte, prefix);
                        continue;
                    }
                    Err(_) => continue,
                    Ok(None) => {}
                }
            }
            if let Ok(Some(columns)) = self.catalog_indices(&relation.table) {
                for &index in columns {
                    let item = &self.items[index];
                    if let Some((_, column)) = scoped_column(item, self.catalog_resolution) {
                        result.add_column(source, column, &item.insert_text, prefix);
                    }
                }
            }
        }
        for relation in &local.derived {
            let source = result.add_source(std::iter::once((relation.name.as_str(), relation.insertion.as_str())));
            result.add_local(source, relation, prefix);
        }
        result.groups.retain(|_, members| members.len() > 1);
        result
    }
}

#[derive(Default)]
struct DuplicateColumns<'a> {
    exact_quoted_case: bool,
    sources: Vec<JoinQualifier>,
    groups: BTreeMap<String, Vec<JoinMember<'a>>>,
}

struct JoinQualifier {
    key: Vec<String>,
    label: String,
    sql: String,
}

struct JoinMember<'a> {
    source: usize,
    name: &'a str,
    sql: &'a str,
}

impl<'a> DuplicateColumns<'a> {
    fn key(&self, name: &str, sql: &str) -> String {
        if self.exact_quoted_case && sql.starts_with('"') { name.to_owned() } else { name.to_ascii_lowercase() }
    }

    fn add_source(&mut self, parts: impl Iterator<Item = (&'a str, &'a str)>) -> usize {
        let mut source = JoinQualifier { key: Vec::new(), label: String::new(), sql: String::new() };
        for (name, sql) in parts {
            if !source.key.is_empty() {
                source.label.push('.');
                source.sql.push('.');
            }
            source.key.push(self.key(name, sql));
            source.label.push_str(name);
            source.sql.push_str(sql);
        }
        self.sources.push(source);
        self.sources.len() - 1
    }

    fn add_local(&mut self, source: usize, relation: &'a LocalRelation, prefix: &str) {
        for column in &relation.columns {
            self.add_column(source, &column.name, &column.insertion, prefix);
        }
    }

    fn add_column(&mut self, source: usize, name: &'a str, sql: &'a str, prefix: &str) {
        if starts_with(name, prefix) {
            self.groups.entry(self.key(name, sql)).or_default().push(JoinMember { source, name, sql });
        }
    }

    fn suppresses(&self, sql: &str) -> bool {
        !self.groups.is_empty() && identifier_value(sql).is_some_and(|name| self.groups.contains_key(&self.key(&name, sql)))
    }

    fn suggestions<'b>(&'b self, replacement: Replacement<'b>) -> impl Iterator<Item = CodeSuggestion> + 'b {
        self.groups.values().flat_map(move |members| {
            members.iter().enumerate().filter_map(move |(index, member)| {
                // A single source can itself project the same name twice.
                if index.checked_sub(1).and_then(|previous| members.get(previous)).is_some_and(|previous| previous.source == member.source)
                    || members.get(index + 1).is_some_and(|next| next.source == member.source)
                {
                    return None;
                }
                let qualifier = &self.sources[member.source];
                let matches = self
                    .sources
                    .iter()
                    .filter(|other| if qualifier.key.len() == 1 { qualifier.key.last() == other.key.last() } else { qualifier.key == other.key });
                if matches.take(2).count() != 1 {
                    return None;
                }
                let insert_text = format!("{}.{}", qualifier.sql, member.sql);
                replacement.fits(&insert_text).then(|| CodeSuggestion { label: format!("{}.{}", qualifier.label, member.name), insert_text })
            })
        })
    }
}

struct CatalogReference<'a> {
    path: &'a [LocalColumn],
    lookup: CatalogLookup<'a>,
}

enum CatalogLookup<'a> {
    Legacy,
    Preferred(&'a str),
    Shadowed,
}

fn preferred_relation_hint(item: &CodeSuggestion) -> Option<String> {
    if !item.insert_text.starts_with('"') {
        return None;
    }
    let (schema, table) = split_quoted_relation(&item.insert_text)?;
    let schema = identifier_value(schema)?;
    let table = identifier_value(table)?;
    if table != item.label || [&schema, &table].iter().any(|part| part.is_empty() || part.contains('.')) {
        return None;
    }
    Some(format!("{schema}.{table}"))
}

fn catalog_name_matches(part: &LocalColumn, name: &str, resolution: CatalogResolution) -> bool {
    if resolution == CatalogResolution::MySql {
        return name.eq_ignore_ascii_case(&part.name);
    }
    if part.insertion.starts_with(['"', '`', '[']) {
        name == part.name
    } else {
        (resolution == CatalogResolution::Legacy || !name.bytes().any(|byte| byte.is_ascii_uppercase())) && name.eq_ignore_ascii_case(&part.name)
    }
}

fn catalog_path_matches(path: &[LocalColumn], name: &str, resolution: CatalogResolution) -> bool {
    if resolution == CatalogResolution::Legacy
        && let [schema, table] = path
        && !name.contains('.')
        && catalog_name_matches(schema, "main", resolution)
    {
        return catalog_name_matches(table, name, resolution);
    }
    let mut parts = name.rsplit('.');
    !path.is_empty()
        && path.iter().rev().all(|part| parts.next().is_some_and(|name| catalog_name_matches(part, name, resolution)))
        && (path.len() == 1 || parts.next().is_none())
}

#[derive(Clone, Copy)]
enum Binding<'a> {
    Local(&'a LocalRelation),
    Base(&'a Relation),
}

struct Ambiguous;

// A connection can use a dialect that folds quoted identifiers. Prefer the SQL spelling,
// then accept a case-folded match only when it identifies a single visible binding.
fn unique_binding<T>(candidates: impl IntoIterator<Item = (bool, T)>) -> Result<Option<T>, Ambiguous> {
    let mut exact = None;
    let mut folded = None;
    let mut ambiguous_fold = false;
    for (strict, candidate) in candidates {
        if strict {
            if exact.replace(candidate).is_some() {
                return Err(Ambiguous);
            }
        } else if folded.replace(candidate).is_some() {
            ambiguous_fold = true;
        }
    }
    match exact {
        Some(candidate) => Ok(Some(candidate)),
        None if ambiguous_fold => Err(Ambiguous),
        None => Ok(folded),
    }
}

fn identifier_match(left_name: &str, left_sql: &str, right: &LocalColumn, resolution: CatalogResolution) -> Option<bool> {
    if !left_name.eq_ignore_ascii_case(&right.name) {
        return None;
    }
    if resolution == CatalogResolution::MySql {
        return Some(left_name == right.name);
    }
    let quoted = |sql: &str| sql.starts_with(['"', '`', '[']);
    let lower = |name: &str| !name.bytes().any(|byte| byte.is_ascii_uppercase());
    let strict = match (quoted(left_sql), quoted(&right.insertion)) {
        (false, false) => true,
        (true, true) => left_name == right.name,
        (true, false) => lower(left_name),
        (false, true) => lower(&right.name),
    };
    if resolution == CatalogResolution::Postgres && !strict { None } else { Some(strict) }
}

fn lookup_cte<'a>(ctes: &'a [LocalRelation], table: &LocalColumn, resolution: CatalogResolution) -> Result<Option<&'a LocalRelation>, Ambiguous> {
    unique_binding(ctes.iter().filter_map(|cte| Some((identifier_match(&cte.name, &cte.insertion, table, resolution)?, cte))))
}

fn qualified_binding<'a>(
    local: &'a LocalScope,
    relations: &'a [Relation],
    qualifier: &[LocalColumn],
    resolution: CatalogResolution,
) -> Result<Option<Binding<'a>>, Ambiguous> {
    let current = std::iter::once((local.ctes.as_slice(), local.derived.as_slice(), relations));
    let correlated = local.correlated.iter().map(|scope| (scope.ctes.as_slice(), scope.derived.as_slice(), scope.relations.as_slice()));
    for (ctes, derived, relations) in current.chain(correlated) {
        if let Some(binding) = scope_binding(ctes, derived, relations, qualifier, resolution)? {
            return Ok(Some(binding));
        }
    }
    Ok(None)
}

fn scope_binding<'a>(
    ctes: &'a [LocalRelation],
    derived: &'a [LocalRelation],
    relations: &'a [Relation],
    qualifier: &[LocalColumn],
    resolution: CatalogResolution,
) -> Result<Option<Binding<'a>>, Ambiguous> {
    let derived = derived.iter().filter_map(|relation| {
        let [name] = qualifier else { return None };
        Some((identifier_match(&relation.name, &relation.insertion, name, resolution)?, Binding::Local(relation)))
    });
    let base = relations.iter().filter_map(|relation| {
        let path = match (&relation.alias, qualifier) {
            (Some(alias), [_]) => std::slice::from_ref(alias),
            (None, [_]) => relation.table.last().map(std::slice::from_ref)?,
            (None, _) if relation.table.len() == qualifier.len() => &relation.table,
            _ => return None,
        };
        let strict = path
            .iter()
            .zip(qualifier)
            .try_fold(true, |strict, (part, filter)| Some(identifier_match(&part.name, &part.insertion, filter, resolution)? && strict))?;
        Some((strict, Binding::Base(relation)))
    });
    match unique_binding(derived.chain(base))? {
        Some(Binding::Base(relation)) => {
            if let [table] = relation.table.as_slice()
                && let Some(cte) = lookup_cte(ctes, table, resolution)?
            {
                return Ok(Some(Binding::Local(cte)));
            }
            Ok(Some(Binding::Base(relation)))
        }
        binding => Ok(binding),
    }
}

fn column_suggestions<'a>(relation: &'a LocalRelation, prefix: &'a str, replacement: Replacement<'a>) -> impl Iterator<Item = CodeSuggestion> + 'a {
    relation
        .columns
        .iter()
        .filter(move |column| starts_with(&column.name, prefix) && replacement.fits(&column.insertion))
        .map(|column| CodeSuggestion { label: format!("{}.{}", relation.name, column.name), insert_text: column.insertion.clone() })
}

fn starts_with(value: &str, prefix: &str) -> bool {
    value.get(..prefix.len()).is_some_and(|head| head.eq_ignore_ascii_case(prefix))
}

fn has_function_signature(item: &CodeSuggestion) -> bool {
    let mut name = item.insert_text.bytes();
    if !name.next().is_some_and(|ch| ch.is_ascii_alphabetic() || ch == b'_') || !name.all(|ch| ch.is_ascii_alphanumeric() || ch == b'_') {
        return false;
    }
    item.label
        .strip_prefix(&item.insert_text)
        .and_then(|signature| signature.strip_prefix('(')?.strip_suffix(')'))
        .is_some_and(|arguments| !arguments.contains(['(', ')']))
}

fn has_sql_expression_prefix(tokens: &[SqlToken<'_>]) -> bool {
    let mut tokens = tokens.iter().skip_while(|token| token.text == "(");
    let is_expression = |token: &SqlToken<'_>| token.keyword("SELECT") || token.keyword("VALUES");
    let Some(first) = tokens.next() else { return false };
    is_expression(first)
        || (first.keyword("WITH") || first.keyword("EXPLAIN") || first.keyword("INSERT")) && tokens.any(is_expression)
        || first.keyword("UPDATE") && tokens.any(|token| token.keyword("SET"))
        || first.keyword("DELETE") && tokens.any(|token| token.keyword("WHERE"))
}

fn scoped_column(item: &CodeSuggestion, resolution: CatalogResolution) -> Option<(&str, &str)> {
    if matches!((resolution, item.insert_text.as_bytes().first()), (CatalogResolution::Postgres, Some(b'"')) | (CatalogResolution::MySql, Some(b'`'))) {
        let field = identifier_value(&item.insert_text)?;
        let table = item.label.strip_suffix(field.as_ref())?.strip_suffix('.')?;
        return (!table.is_empty()).then(|| (table, &item.label[table.len() + 1..]));
    }
    let (table, field) = item.label.rsplit_once('.')?;
    (identifier_value(&item.insert_text)? == field && item.insert_text.starts_with(['"', '`'])).then_some((table, field))
}

fn relation_suggestion(item: &CodeSuggestion) -> bool {
    if let Some((schema, table)) = split_quoted_relation(&item.insert_text)
        && let (Some(schema), Some(table)) = (identifier_value(schema), identifier_value(table))
    {
        return item.label == table || item.label.strip_prefix(schema.as_ref()).and_then(|remainder| remainder.strip_prefix('.')) == Some(table.as_ref());
    }
    item.insert_text.starts_with(['"', '`']) && identifier_value(&item.insert_text).is_some_and(|name| name == item.label)
}

fn token_at(text: &str, caret: usize, explicit: bool, double_quote_identifiers: bool, resolution: CatalogResolution) -> Option<Range<usize>> {
    let identifier = |ch: char| ch.is_alphanumeric() || matches!(ch, '_' | '$' | '.');
    let before = &text[..caret];
    let start = before.char_indices().rev().find(|&(_, c)| !identifier(c)).map_or(0, |(i, c)| i + c.len_utf8());
    if start == caret && !explicit {
        return None;
    }
    if scan_sql(before, double_quote_identifiers, resolution).1.is_some() {
        return None;
    }
    let end = text[caret..].char_indices().find(|&(_, c)| !identifier(c)).map_or(text.len(), |(i, _)| caret + i);
    Some(start..end)
}

struct QuotedMember {
    token: Range<usize>,
    quote: char,
    dot: usize,
}

fn quoted_member_at(text: &str, caret: usize, tokens: &[SqlToken<'_>], incomplete: Option<usize>) -> Option<QuotedMember> {
    let (start, end) = if let Some(start) = incomplete.filter(|&start| caret == text.len() && start < caret) {
        (start, caret)
    } else {
        let previous = tokens[..tokens.partition_point(|token| token.start < caret)].last()?;
        let end = previous.start + previous.text.len();
        if caret >= end || text[end..].starts_with(|ch: char| ch.is_alphanumeric() || matches!(ch, '_' | '$' | '"' | '`')) {
            return None;
        }
        (previous.start, end)
    };
    let quote = match text.as_bytes()[start] {
        b'"' => '"',
        b'`' => '`',
        _ => return None,
    };
    let dot = tokens[..tokens.partition_point(|token| token.start < start)].last()?;
    (dot.text == ".").then_some(QuotedMember { token: start..end, quote, dot: dot.start })
}

fn decode_quoted_prefix(prefix: &str, quote: char) -> Option<Cow<'_, str>> {
    if !prefix.contains(quote) {
        return Some(Cow::Borrowed(prefix));
    }
    // A caret between the two characters of a doubled delimiter has no exact identifier prefix.
    let mut rest = prefix;
    while let Some((_, tail)) = rest.split_once(quote) {
        rest = tail.strip_prefix(quote)?;
    }
    Some(Cow::Owned(prefix.replace(&format!("{quote}{quote}"), &quote.to_string())))
}

fn after_quote(mut text: &[u8], quote: u8, backslash_escapes: bool) -> Option<&[u8]> {
    loop {
        let (&ch, tail) = text.split_first()?;
        text = tail;
        match ch {
            b'\\' if backslash_escapes => text = text.get(1..)?,
            ch if ch == quote && text.first() == Some(&quote) => text = &text[1..],
            ch if ch == quote => return Some(text),
            _ => {}
        }
    }
}

fn quoted_identifier(mut text: &[u8]) -> bool {
    loop {
        let Some((&quote @ (b'"' | b'`'), rest)) = text.split_first() else { return false };
        match after_quote(rest, quote, false) {
            Some([]) => return true,
            Some([b'.', rest @ ..]) => text = rest,
            _ => return false,
        }
    }
}

fn split_quoted_relation(text: &str) -> Option<(&str, &str)> {
    let (&quote @ (b'"' | b'`'), rest) = text.as_bytes().split_first()? else { return None };
    let [b'.', table @ ..] = after_quote(rest, quote, false)? else { return None };
    if table.first() != Some(&quote) || !after_quote(&table[1..], quote, false)?.is_empty() {
        return None;
    }
    let (schema, table) = text.split_at(text.len() - table.len());
    Some((schema.strip_suffix('.')?, table))
}

fn dollar_delimiter(text: &[u8]) -> Option<&[u8]> {
    if text.get(1) == Some(&b'$') {
        return text.get(..2);
    }
    if !text.get(1).is_some_and(|ch| ch.is_ascii_alphabetic() || *ch == b'_') {
        return None;
    }
    let close = text[1..].iter().position(|ch| !ch.is_ascii_alphanumeric() && *ch != b'_')? + 1;
    (text[close] == b'$').then(|| &text[..=close])
}

#[derive(Clone, Copy)]
struct SqlToken<'a> {
    text: &'a str,
    start: usize,
    identifier: bool,
}

impl SqlToken<'_> {
    fn keyword(self, keyword: &str) -> bool {
        self.identifier && self.text.eq_ignore_ascii_case(keyword)
    }
}

fn identifier_value(text: &str) -> Option<Cow<'_, str>> {
    let (&quote, rest) = text.as_bytes().split_first()?;
    let delimiter = match quote {
        b'"' => "\"",
        b'`' => "`",
        b'[' => return text.strip_prefix('[')?.strip_suffix(']').map(Cow::Borrowed),
        _ => return Some(Cow::Borrowed(text)),
    };
    if !after_quote(rest, quote, false)?.is_empty() {
        return None;
    }
    let value = &text[1..text.len() - 1];
    Some(if value.contains(delimiter) { Cow::Owned(value.replace(&delimiter.repeat(2), delimiter)) } else { Cow::Borrowed(value) })
}

#[cfg(test)]
fn sql_tokens(source: &str) -> (Vec<SqlToken<'_>>, bool) {
    let (tokens, incomplete) = scan_sql(source, false, CatalogResolution::Legacy);
    (tokens, incomplete.is_none())
}

fn scan_sql(source: &str, double_quote_identifiers: bool, resolution: CatalogResolution) -> (Vec<SqlToken<'_>>, Option<usize>) {
    let mut text = source.as_bytes();
    let mut tokens = Vec::new();
    let word = |ch: u8| ch.is_ascii_alphanumeric() || !ch.is_ascii() || matches!(ch, b'_' | b'$');
    while let Some((&first, rest)) = text.split_first() {
        let start = source.len() - text.len();
        let len = text.len();
        let identifier = match text {
            [b'-', b'-', tail @ ..] | [b'#', tail @ ..] if !text.starts_with(b"#>") && !text.starts_with(b"#-") => {
                let Some(newline) = tail.iter().position(|&ch| ch == b'\n') else { return (tokens, Some(start)) };
                text = &tail[newline + 1..];
                continue;
            }
            [b'/', b'*', tail @ ..] => {
                let mut depth = 1;
                text = tail;
                while let Some((&_, tail)) = text.split_first() {
                    match text {
                        [b'/', b'*', after @ ..] => {
                            depth += 1;
                            text = after;
                        }
                        [b'*', b'/', after @ ..] => {
                            depth -= 1;
                            text = after;
                            if depth == 0 {
                                break;
                            }
                        }
                        _ => text = tail,
                    }
                }
                if depth != 0 {
                    return (tokens, Some(start));
                }
                continue;
            }
            [b'\'' | b'"' | b'`', ..] => {
                let backslash_escapes = first == b'\'' || first == b'"' && !double_quote_identifiers;
                let Some(after) = after_quote(rest, first, backslash_escapes) else { return (tokens, Some(start)) };
                text = after;
                first == b'`' || first == b'"' && resolution != CatalogResolution::MySql
            }
            [b'[', tail @ ..]
                if start == 0 || source.as_bytes().get(start - 1).is_some_and(|&ch| ch.is_ascii_whitespace() || matches!(ch, b'(' | b',' | b'.')) =>
            {
                let Some(close) = tail.iter().position(|&ch| ch == b']') else { return (tokens, Some(start)) };
                text = &tail[close + 1..];
                resolution != CatalogResolution::MySql
            }
            _ if first.is_ascii_whitespace() => {
                text = rest;
                continue;
            }
            _ => {
                let delimiter = (first == b'$').then(|| dollar_delimiter(text)).flatten();
                if let Some(delimiter) = delimiter {
                    let body = &text[delimiter.len()..];
                    let Some(close) = body.windows(delimiter.len()).position(|candidate| candidate == delimiter) else { return (tokens, Some(start)) };
                    text = &body[close + delimiter.len()..];
                    false
                } else if word(first) {
                    let end = rest.iter().position(|&ch| !word(ch)).map_or(text.len(), |index| index + 1);
                    text = &text[end..];
                    true
                } else {
                    text = rest;
                    false
                }
            }
        };
        tokens.push(SqlToken { text: &source[start..start + len - text.len()], start, identifier });
    }
    (tokens, None)
}

struct Relation {
    table: Vec<LocalColumn>,
    alias: Option<LocalColumn>,
}

fn named(token: SqlToken<'_>) -> Option<LocalColumn> {
    token.identifier.then_some(())?;
    Some(LocalColumn { name: identifier_value(token.text)?.into_owned(), insertion: token.text.into() })
}

fn qualifier_at(tokens: &[SqlToken<'_>], dot: usize) -> Option<(Vec<LocalColumn>, usize)> {
    let index = tokens.binary_search_by_key(&dot, |token| token.start).ok()?;
    let mut parts = Vec::new();
    let mut start = dot;
    let mut before = &tokens[..index];
    while let Some((&token, rest)) = before.split_last() {
        start = token.start;
        parts.push(named(token)?);
        let Some((separator, rest)) = rest.split_last().filter(|(separator, _)| separator.text == ".") else { break };
        if separator.start + 1 != token.start {
            break;
        }
        before = rest;
    }
    parts.reverse();
    (!parts.is_empty()).then_some((parts, start))
}

fn quoted_schema_at<'a>(tokens: &[SqlToken<'a>], dot: usize, resolution: CatalogResolution) -> Option<Cow<'a, str>> {
    let index = tokens.binary_search_by_key(&dot, |token| token.start).ok()?;
    let schema = tokens[..index].last()?;
    let quoted = if resolution == CatalogResolution::MySql { schema.text.starts_with('`') } else { schema.text.starts_with(['"', '`', '[']) };
    if tokens[index].text != "." || !quoted || !after_relation_starter(&tokens[..index], schema.start) {
        return None;
    }
    identifier_value(schema.text)
}

fn statement_tokens<'a, 'sql>(tokens: &'a [SqlToken<'sql>], caret: usize) -> &'a [SqlToken<'sql>] {
    let start = tokens.iter().rposition(|token| token.start < caret && token.text == ";").map_or(0, |index| index + 1);
    let end = tokens.iter().position(|token| token.start >= caret && token.text == ";").unwrap_or(tokens.len());
    &tokens[start..end]
}

fn is_distinct_from(tokens: &[SqlToken<'_>], index: usize) -> bool {
    index >= 2
        && tokens[index].keyword("FROM")
        && tokens[index - 1].keyword("DISTINCT")
        && (tokens[index - 2].keyword("IS") || (index >= 3 && tokens[index - 2].keyword("NOT") && tokens[index - 3].keyword("IS")))
}

fn follows_dot(tokens: &[SqlToken<'_>], index: usize) -> bool {
    index.checked_sub(1).and_then(|previous| tokens.get(previous)).is_some_and(|dot| dot.text == "." && dot.start + 1 == tokens[index].start)
}

/// Indices of the top-level separators before relations in this query branch.
fn relation_starters(tokens: &[SqlToken<'_>]) -> impl Iterator<Item = usize> {
    let mut depth = 0usize;
    let mut in_from = false;
    tokens.iter().copied().enumerate().filter_map(move |(index, token)| {
        match token.text {
            "(" | "[" => depth += 1,
            ")" | "]" => depth = depth.saturating_sub(1),
            _ => {}
        }
        if depth != 0 || follows_dot(tokens, index) {
            return None;
        }
        if token.keyword("FROM") && !is_distinct_from(tokens, index) {
            in_from = true;
            return Some(index);
        }
        if scope::ends_from(token) || token.keyword("SELECT") || token.text == ";" {
            in_from = false;
        }
        (token.keyword("JOIN") || in_from && token.text == ",").then_some(index)
    })
}

fn after_relation_starter(tokens: &[SqlToken<'_>], start: usize) -> bool {
    let prefix = &tokens[..tokens.partition_point(|token| token.start < start)];
    write_target_starter(prefix).is_some_and(|index| index + 1 == prefix.len())
        || relation_starters(prefix).last().is_some_and(|index| index + 1 == prefix.len())
}

fn write_target_starter(tokens: &[SqlToken<'_>]) -> Option<usize> {
    match tokens {
        [update, ..] if update.keyword("UPDATE") => Some(0),
        [insert, into, ..] if insert.keyword("INSERT") && into.keyword("INTO") => Some(1),
        _ => None,
    }
}

fn visible_relations(tokens: &[SqlToken<'_>]) -> Vec<Relation> {
    // INSERT SELECT reads from its SELECT sources. Only UPDATE's target is in
    // scope for an expression outside a child query.
    write_target_starter(tokens)
        .filter(|&index| tokens[index].keyword("UPDATE"))
        .into_iter()
        .chain(relation_starters(tokens))
        .filter_map(|index| parse_relation(&tokens[index + 1..], tokens[index].keyword("UPDATE")))
        .collect()
}

fn select_expression(tokens: &[SqlToken<'_>], start: usize, reject_merged_columns: bool) -> bool {
    let mut depth = 0usize;
    let mut select = false;
    let mut in_expression = false;
    let mut after_join = false;
    let mut in_on = false;
    for (index, token) in tokens.iter().enumerate() {
        match token.text {
            "(" | "[" => depth += 1,
            ")" | "]" => depth = depth.saturating_sub(1),
            _ if depth == 0 && !follows_dot(tokens, index) => {
                if !select && ["UPDATE", "INSERT", "DELETE", "MERGE"].into_iter().any(|keyword| token.keyword(keyword)) {
                    return false;
                }
                // These joins can make the unqualified column an intentional
                // merged value, particularly with FULL OUTER JOIN.
                if reject_merged_columns && (token.keyword("NATURAL") || token.keyword("USING") && tokens.get(index + 1).is_some_and(|next| next.text == "(")) {
                    return false;
                }
                select |= token.keyword("SELECT");
                let join = token.keyword("JOIN");
                let comma = token.text == ",";
                let from = token.keyword("FROM") && !is_distinct_from(tokens, index);
                if token.start < start {
                    let clause = scope::ends_from(*token);
                    let by = token.keyword("BY")
                        && index.checked_sub(1).is_some_and(|previous| tokens[previous].keyword("GROUP") || tokens[previous].keyword("ORDER"));
                    if by || ["SELECT", "WHERE", "HAVING", "QUALIFY"].into_iter().any(|keyword| token.keyword(keyword)) {
                        in_expression = true;
                    } else if join || from || clause || (in_on && comma) {
                        in_expression = false;
                    }
                    if token.keyword("ON") {
                        in_on = after_join;
                        in_expression |= in_on;
                    } else if join || comma || from || clause {
                        after_join = join;
                        in_on = false;
                    }
                } else if in_on && (join || comma) {
                    // The query's later sources are unavailable in this predicate.
                    return false;
                }
            }
            _ => {}
        }
    }
    select && in_expression
}

fn parse_relation(mut tokens: &[SqlToken<'_>], update: bool) -> Option<Relation> {
    let mut parts = Vec::new();
    loop {
        let (&part, rest) = tokens.split_first()?;
        parts.push(named(part)?);
        tokens = rest;
        if tokens.first().is_none_or(|token| token.text != ".") {
            break;
        }
        tokens = &tokens[1..];
    }
    let is_alias = |token: SqlToken<'_>| {
        token.identifier
            && (!update || !token.keyword("SET"))
            && ![
                "WHERE",
                "LEFT",
                "RIGHT",
                "FULL",
                "INNER",
                "OUTER",
                "CROSS",
                "NATURAL",
                "JOIN",
                "GROUP",
                "HAVING",
                "ORDER",
                "ON",
                "USING",
                "LIMIT",
                "OFFSET",
                "FETCH",
                "UNION",
                "INTERSECT",
                "EXCEPT",
                "WINDOW",
                "FOR",
                "RETURNING",
            ]
            .iter()
            .any(|keyword| token.keyword(keyword))
    };
    let alias =
        if tokens.first().is_some_and(|token| token.keyword("AS")) { tokens.get(1).copied() } else { tokens.first().copied().filter(|&token| is_alias(token)) };
    Some(Relation { table: parts, alias: alias.and_then(named) })
}

#[cfg(test)]
#[path = "code_completion_tests.rs"]
mod tests;
