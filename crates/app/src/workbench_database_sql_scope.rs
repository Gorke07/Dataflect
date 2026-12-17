//! Share the selection and cursor rules of native read-only SQL editors.

use std::ops::Range;

use database::SqlDialect;

use super::*;

pub(super) enum Scope<'a> {
    Selection(&'a str),
    Statement { draft: &'a str, range: Range<usize> },
}

impl Scope<'_> {
    pub(super) fn text(&self) -> &str {
        match self {
            Self::Selection(text) => text,
            Self::Statement { draft, range } => &draft[range.clone()],
        }
    }
}

pub(super) fn resolve(field: &TextField, dialect: SqlDialect) -> Result<Option<Scope<'_>>, ()> {
    let draft = field.text();
    if draft.trim().is_empty() {
        return Ok(None);
    }
    let selection = field.code_selection_or_cursor();
    if !selection.is_empty() {
        let selected = draft.get(selection).ok_or(())?;
        return Ok((!selected.trim().is_empty()).then_some(Scope::Selection(selected)));
    }
    let range = database::sql_statement_at(draft, dialect, selection.start).map_err(|_| ())?.ok_or(())?;
    Ok(Some(Scope::Statement { draft, range }))
}

pub(super) fn run_label(field: Option<&TextField>) -> &'static str {
    if field.is_some_and(|field| !field.code_selection_or_cursor().is_empty()) { t("Run selection") } else { t("Run statement") }
}

pub(super) fn explain_label(field: Option<&TextField>) -> &'static str {
    if field.is_some_and(|field| !field.code_selection_or_cursor().is_empty()) { t("Explain selection") } else { t("Explain query") }
}

pub(super) fn unavailable() -> &'static str {
    t("Select one SQL statement or place the cursor in a complete statement.")
}
