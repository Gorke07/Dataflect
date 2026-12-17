//! Additional exact values retained while reading a SQLite preview.

use std::collections::HashMap;

use rusqlite::types::ValueRef;

use super::{Cell, Error, Preview};

const MAX_CELL_BYTES: usize = 64 * 1024;
const MAX_RETAINED_BYTES: usize = 1024 * 1024;

/// A SQLite preview with exact text and binary values retained for inspection.
#[derive(Clone)]
pub struct InspectablePreview {
    pub preview: Preview,
    exact: RetainedCells,
}

/// The exact value of a text or BLOB cell from the original execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExactCell<'a> {
    Text(&'a str),
    Blob(&'a [u8]),
}

impl InspectablePreview {
    /// Look up an original cell by its zero-based preview row and column.
    ///
    /// Exact values already present in the preview are always available. For
    /// clipped cells, retention allows up to 64 KiB per value and 1 MiB of
    /// additional values per result. Invalid UTF-8 text has no exact value.
    pub fn exact_cell(&self, row: usize, column: usize) -> Option<ExactCell<'_>> {
        match self.preview.rows.get(row)?.get(column)? {
            Cell::Text { value, complete: true } => Some(ExactCell::Text(value)),
            Cell::Blob { prefix, length } if prefix.len() == *length => Some(ExactCell::Blob(prefix)),
            Cell::Text { complete: false, .. } | Cell::Blob { .. } => self.exact.cells.get(&(row, column)).map(OwnedExactCell::borrow),
            _ => None,
        }
    }

    pub(super) fn capture(load: impl FnOnce(&mut RetainedCells) -> Result<Preview, Error>) -> Result<Self, Error> {
        Self::capture_limited(MAX_RETAINED_BYTES, load)
    }

    pub(super) fn capture_limited(byte_limit: usize, load: impl FnOnce(&mut RetainedCells) -> Result<Preview, Error>) -> Result<Self, Error> {
        let mut exact = RetainedCells { byte_limit, ..RetainedCells::default() };
        let preview = load(&mut exact)?;
        Ok(Self { preview, exact })
    }
}

impl From<Preview> for InspectablePreview {
    fn from(preview: Preview) -> Self {
        Self { preview, exact: RetainedCells::default() }
    }
}

impl std::fmt::Debug for InspectablePreview {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("InspectablePreview").field("preview", &self.preview).field("retained_cells", &self.exact.cells.len()).finish()
    }
}

#[derive(Clone)]
enum OwnedExactCell {
    Text(String),
    Blob(Vec<u8>),
}

impl OwnedExactCell {
    fn borrow(&self) -> ExactCell<'_> {
        match self {
            Self::Text(value) => ExactCell::Text(value),
            Self::Blob(value) => ExactCell::Blob(value),
        }
    }
}

#[derive(Clone, Default)]
pub(super) struct RetainedCells {
    cells: HashMap<(usize, usize), OwnedExactCell>,
    bytes: usize,
    byte_limit: usize,
}

impl RetainedCells {
    pub(super) fn record(&mut self, row: usize, column: usize, raw: ValueRef<'_>, cell: &Cell) {
        let limit = MAX_CELL_BYTES.min(self.byte_limit - self.bytes);
        let value = match (raw, cell) {
            (ValueRef::Text(bytes), Cell::Text { complete: false, .. }) if bytes.len() <= limit => {
                let Ok(text) = std::str::from_utf8(bytes) else { return };
                self.bytes += bytes.len();
                OwnedExactCell::Text(text.to_owned())
            }
            (ValueRef::Blob(bytes), Cell::Blob { prefix, .. }) if bytes.len() > prefix.len() && bytes.len() <= limit => {
                self.bytes += bytes.len();
                OwnedExactCell::Blob(bytes.to_vec())
            }
            _ => return,
        };
        self.cells.insert((row, column), value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BrowseRequest, QueryCancellation, Relation, RelationKind, sqlite_inspectable_preview_cancellable, sqlite_inspectable_relation_page};
    use rusqlite::Connection;

    #[test]
    fn exact_cells_share_the_query_execution_and_reject_invalid_text() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let result = sqlite_inspectable_preview_cancellable(
            file.path(),
            "SELECT hex(randomblob(180)) AS randomized, 'short', zeroblob(0), CAST(x'FF' AS TEXT), zeroblob(65537), 42, NULL",
            &QueryCancellation::default(),
        )
        .unwrap();
        let Cell::Text { value: prefix, complete: false } = &result.preview.rows[0][0] else {
            panic!("randomized text must be clipped in the grid");
        };
        let Some(ExactCell::Text(full)) = result.exact_cell(0, 0) else {
            panic!("full randomized text missing from inspection");
        };
        assert_eq!(full.len(), 360);
        assert!(full.starts_with(prefix));
        assert_eq!(result.exact_cell(0, 1), Some(ExactCell::Text("short")));
        assert_eq!(result.exact_cell(0, 2), Some(ExactCell::Blob(&[])));
        for column in 3..=7 {
            assert_eq!(result.exact_cell(0, column), None);
        }
        assert_eq!(result.exact_cell(1, 0), None);
        let preview_only: InspectablePreview = result.preview.into();
        assert_eq!(preview_only.exact_cell(0, 0), None);
        assert_eq!(preview_only.exact_cell(0, 1), Some(ExactCell::Text("short")));
    }

    #[test]
    fn exact_relation_values_do_not_change_when_the_source_row_changes() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let connection = Connection::open(file.path()).unwrap();
        connection.execute_batch("CREATE TABLE items (id INT PRIMARY KEY, note TEXT, payload BLOB)").unwrap();
        let exact_text = "é".repeat(110);
        let exact_bytes = (0..=200).collect::<Vec<u8>>();
        connection.execute("INSERT INTO items VALUES (1, ?1, ?2)", rusqlite::params![exact_text, exact_bytes]).unwrap();
        let relation = Relation { name: "items".into(), kind: RelationKind::Table };
        let page = sqlite_inspectable_relation_page(file.path(), &relation, &BrowseRequest::default()).unwrap();
        connection.execute_batch("UPDATE items SET note = 'changed', payload = x'00'").unwrap();
        assert_eq!(page.exact_cell(0, 1), Some(ExactCell::Text(&exact_text)));
        assert_eq!(page.exact_cell(0, 2), Some(ExactCell::Blob(&exact_bytes)));
    }

    #[test]
    fn exact_cell_budget_is_bounded_without_omitting_grid_rows() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let result = sqlite_inspectable_preview_cancellable(
            file.path(),
            "WITH RECURSIVE seq(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM seq WHERE n<18)
             SELECT zeroblob(65536) AS payload, 'short' AS short FROM seq",
            &QueryCancellation::default(),
        )
        .unwrap();
        assert_eq!(result.preview.rows.len(), 18);
        let retained = (0..18).filter_map(|row| match result.exact_cell(row, 0) {
            Some(ExactCell::Blob(bytes)) => Some(bytes.len()),
            _ => None,
        });
        assert_eq!(retained.sum::<usize>(), MAX_RETAINED_BYTES);
        assert!(result.exact_cell(15, 0).is_some());
        assert_eq!(result.exact_cell(16, 0), None);
        assert_eq!(result.exact_cell(17, 1), Some(ExactCell::Text("short")));
    }
}
