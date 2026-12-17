//! Compare two complete table data receipts by exact typed primary key.

use std::collections::{BTreeMap, BTreeSet};

use super::driver::{
    DataScanCursor, DataScanPage, DataScanRow, DataSnapshot, DataTransferPlan, DisplayValue, IndexedTransferRow, KeyPart, MAX_DATA_TRANSFER_ROWS,
    data::{DataColumn, DataRow, Digest, TransferRow},
};

const MAX_DISPLAYED_ROWS: usize = 200;
const MAX_DISPLAYED_CELLS: usize = 16;
const MAX_DISPLAY_BYTES: usize = 512 * 1024;
const MAX_JOB_CANDIDATES: usize = 50_000;

#[derive(Debug, Eq, PartialEq)]
pub(super) struct Comparison {
    pub(super) key_columns: Vec<String>,
    pub(super) source_only: usize,
    pub(super) target_only: usize,
    pub(super) changed: usize,
    pub(super) unchanged: usize,
    pub(super) omitted: usize,
    pub(super) differences: Vec<RowDifference>,
    pub(super) paged: bool,
    pub(super) target_deletion_unverified: bool,
    transfer_layouts: Option<(Digest, Digest)>,
    job_candidates: Option<JobCandidates>,
}

#[derive(Debug, Eq, PartialEq)]
pub(super) struct JobCandidates {
    pub(super) source_layout: Digest,
    pub(super) target_layout: Digest,
    pub(super) rows: Vec<IndexedTransferRow>,
    pub(super) boundary_found: bool,
    pub(super) truncated: bool,
}

impl Comparison {
    pub(super) fn pending() -> Self {
        Self::empty(Vec::new(), None, true)
    }

    fn empty(key_columns: Vec<String>, transfer_layouts: Option<(Digest, Digest)>, paged: bool) -> Self {
        Self {
            key_columns,
            source_only: 0,
            target_only: 0,
            changed: 0,
            unchanged: 0,
            omitted: 0,
            differences: Vec::new(),
            transfer_layouts,
            paged,
            target_deletion_unverified: false,
            job_candidates: None,
        }
    }

    pub(super) fn job_candidates(&self) -> Option<&JobCandidates> {
        self.job_candidates.as_ref()
    }

    pub(super) fn transfer_plan(&self, rows: &[usize]) -> Result<DataTransferPlan, TransferSelectionError> {
        if rows.is_empty() {
            return Err(TransferSelectionError::Empty);
        }
        if rows.len() > MAX_DATA_TRANSFER_ROWS {
            return Err(TransferSelectionError::TooMany);
        }
        let (source, target) = self.transfer_layouts.ok_or(TransferSelectionError::Unavailable)?;
        let ordered = rows.iter().copied().collect::<BTreeSet<_>>();
        if ordered.len() != rows.len() {
            return Err(TransferSelectionError::InvalidSelection);
        }
        let selections = ordered.into_iter().map(|index| self.differences.get(index).and_then(|difference| difference.transfer.as_ref()));
        if self.paged {
            let rows = selections
                .map(|selection| match selection {
                    Some(TransferSelection::Indexed(row)) => Ok(row.clone()),
                    _ => Err(TransferSelectionError::InvalidSelection),
                })
                .collect::<Result<Vec<_>, _>>()?;
            DataTransferPlan::new_indexed(source, target, rows).ok_or(TransferSelectionError::InvalidSelection)
        } else {
            let rows = selections
                .map(|selection| match selection {
                    Some(TransferSelection::Snapshot(row)) => Ok(row.clone()),
                    _ => Err(TransferSelectionError::InvalidSelection),
                })
                .collect::<Result<Vec<_>, _>>()?;
            Ok(DataTransferPlan::new(source, target, rows))
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum TransferSelectionError {
    Empty,
    TooMany,
    Unavailable,
    InvalidSelection,
}

#[derive(Debug, Eq, PartialEq)]
pub(super) struct RowDifference {
    pub(super) kind: DifferenceKind,
    pub(super) key: Vec<DisplayValue>,
    pub(super) cells: Vec<CellDifference>,
    pub(super) omitted_cells: usize,
    transfer: Option<TransferSelection>,
}

#[derive(Debug, Eq, PartialEq)]
enum TransferSelection {
    Snapshot(TransferRow),
    Indexed(IndexedTransferRow),
}

impl RowDifference {
    pub(super) fn can_transfer(&self) -> bool {
        self.transfer.is_some()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum DifferenceKind {
    SourceOnly,
    TargetOnly,
    Changed,
}

#[derive(Debug, Eq, PartialEq)]
pub(super) struct CellDifference {
    pub(super) column: String,
    pub(super) source: Option<DisplayValue>,
    pub(super) target: Option<DisplayValue>,
}

#[derive(Debug, Eq, PartialEq)]
pub(super) enum CompareError {
    DifferentEngine,
    DifferentColumns,
    IncompatibleColumn(String),
    DifferentPrimaryKey,
    DuplicateKey,
    ReadFailed,
}

pub(super) fn compare(source: &DataSnapshot, target: &DataSnapshot) -> Result<Comparison, CompareError> {
    if source.engine != target.engine {
        return Err(CompareError::DifferentEngine);
    }

    let source_keys = key_columns(&source.columns);
    let target_keys = key_columns(&target.columns);
    let key_columns = matching_keys(&source.columns, &source_keys, &target.columns, &target_keys)?;

    let columns = compatible_columns(&source.columns, &target.columns)?;
    let left = row_index(&source.rows)?;
    let right = row_index(&target.rows)?;
    let indexes = DisplayIndexes { source: &source_keys, target: &target_keys, columns: &columns, source_columns: &source.columns };
    let transfer_layouts = source.layout_revision.zip(target.layout_revision);
    let mut output = Comparison::empty(key_columns, transfer_layouts, false);
    let mut used_bytes = 0;
    for key in left.keys().chain(right.keys()).copied().collect::<BTreeSet<_>>() {
        let (before, after) = (left.get(key).copied(), right.get(key).copied());
        let kind = match (before, after) {
            (Some(before), Some(after)) => {
                if columns.iter().enumerate().all(|(lhs, &rhs)| before.cells[lhs].digest == after.cells[rhs].digest) {
                    output.unchanged += 1;
                    continue;
                }
                output.changed += 1;
                DifferenceKind::Changed
            }
            (Some(_), None) => {
                output.source_only += 1;
                DifferenceKind::SourceOnly
            }
            (None, Some(_)) => {
                output.target_only += 1;
                DifferenceKind::TargetOnly
            }
            (None, None) => continue,
        };
        if output.differences.len() == MAX_DISPLAYED_ROWS {
            output.omitted += 1;
            continue;
        }
        if let Some((mut difference, bytes)) = indexes.difference(kind, before, after) {
            if used_bytes + bytes > MAX_DISPLAY_BYTES {
                output.omitted += 1;
            } else {
                let reviewable = kind != DifferenceKind::TargetOnly
                    || target.deletion_supported
                        && difference
                            .key
                            .iter()
                            .all(|value| matches!(value, DisplayValue::Text { truncated: false, .. } | DisplayValue::Blob { truncated: false, .. }));
                if transfer_layouts.is_some() && reviewable {
                    difference.transfer = transfer_row(before, after).map(TransferSelection::Snapshot);
                }
                used_bytes += bytes;
                output.differences.push(difference);
            }
        }
    }
    output.target_deletion_unverified = output.target_only > 0 && transfer_layouts.is_some() && !target.deletion_supported;
    Ok(output)
}

struct PageRows {
    rows: std::iter::Peekable<std::vec::IntoIter<DataScanRow>>,
    next: Option<DataScanCursor>,
}

impl PageRows {
    fn new(page: DataScanPage) -> Self {
        let next = page.next_cursor();
        Self { rows: page.rows.into_iter().peekable(), next }
    }

    fn cursor(&mut self) -> Option<DataScanCursor> {
        if self.rows.peek().is_none() { self.next.take() } else { None }
    }
}

/// Merge the ordered key streams with at most one page from each side in memory.
pub(super) fn compare_paged<E: From<CompareError> + Send>(
    read_source: impl FnMut(Option<&DataScanCursor>) -> Result<DataScanPage, E> + Send,
    read_target: impl FnMut(Option<&DataScanCursor>) -> Result<DataScanPage, E>,
) -> Result<Comparison, E> {
    merge_pages(read_source, read_target, None)
}

pub(super) fn compare_paged_for_job<E: From<CompareError> + Send>(
    read_source: impl FnMut(Option<&DataScanCursor>) -> Result<DataScanPage, E> + Send,
    read_target: impl FnMut(Option<&DataScanCursor>) -> Result<DataScanPage, E>,
    after: Option<Digest>,
    mut hash_key: impl FnMut(&[KeyPart]) -> Digest,
) -> Result<Comparison, E> {
    let boundary = after.map(|digest| JobBoundary { digest, hash_key: &mut hash_key });
    merge_pages(read_source, read_target, boundary)
}

struct JobBoundary<'a> {
    digest: Digest,
    hash_key: &'a mut dyn FnMut(&[KeyPart]) -> Digest,
}

fn read_both<E: From<CompareError> + Send>(
    source: impl FnOnce() -> Result<DataScanPage, E> + Send,
    target: impl FnOnce() -> Result<DataScanPage, E>,
) -> Result<(DataScanPage, DataScanPage), E> {
    std::thread::scope(|scope| {
        let source = scope.spawn(source);
        let target = target();
        let source = source.join().map_err(|_| CompareError::ReadFailed)?;
        Ok((source?, target?))
    })
}

fn merge_pages<E: From<CompareError> + Send>(
    mut read_source: impl FnMut(Option<&DataScanCursor>) -> Result<DataScanPage, E> + Send,
    mut read_target: impl FnMut(Option<&DataScanCursor>) -> Result<DataScanPage, E>,
    mut boundary: Option<JobBoundary<'_>>,
) -> Result<Comparison, E> {
    let (source, target) = read_both(|| read_source(None), || read_target(None))?;
    let keys = matching_keys(&source.columns, &key_columns(&source.columns), &target.columns, &key_columns(&target.columns))?;
    compatible_columns(&source.columns, &target.columns)?;
    let layouts = source.layout_revision.zip(target.layout_revision);
    let mut output = Comparison::empty(keys, layouts, true);
    output.job_candidates = layouts.map(|(source_layout, target_layout)| JobCandidates {
        source_layout,
        target_layout,
        rows: Vec::new(),
        boundary_found: boundary.is_none(),
        truncated: false,
    });
    let mut source = PageRows::new(source);
    let mut target = PageRows::new(target);
    loop {
        use std::cmp::Ordering::{Equal, Greater, Less};
        match (source.cursor(), target.cursor()) {
            (Some(left), Some(right)) => {
                let (left, right) = read_both(|| read_source(Some(&left)), || read_target(Some(&right)))?;
                source = PageRows::new(left);
                target = PageRows::new(right);
            }
            (Some(after), None) => source = PageRows::new(read_source(Some(&after))?),
            (None, Some(after)) => target = PageRows::new(read_target(Some(&after))?),
            (None, None) => {}
        }
        let (before, after) = match (source.rows.peek(), target.rows.peek()) {
            (None, None) => break,
            (Some(_), None) => (source.rows.next(), None),
            (None, Some(_)) => (None, target.rows.next()),
            (Some(left), Some(right)) => match left.key.cmp(&right.key) {
                Less => (source.rows.next(), None),
                Greater => (None, target.rows.next()),
                Equal => (source.rows.next(), target.rows.next()),
            },
        };
        let past_boundary = boundary.is_none();
        if let (Some(row), Some(boundary_key), Some(candidates)) = (&before, boundary.as_mut(), &mut output.job_candidates)
            && (boundary_key.hash_key)(&row.key) == boundary_key.digest
        {
            candidates.boundary_found = true;
            boundary = None;
        }
        let (kind, row, target_revision) = match (before, after) {
            (Some(left), Some(right)) if left.revision == right.revision => {
                output.unchanged += 1;
                continue;
            }
            (Some(left), Some(right)) => (DifferenceKind::Changed, left, Some(right.revision)),
            (Some(left), None) => (DifferenceKind::SourceOnly, left, None),
            (None, Some(right)) => (DifferenceKind::TargetOnly, right, None),
            (None, None) => continue,
        };
        match kind {
            DifferenceKind::SourceOnly => output.source_only += 1,
            DifferenceKind::TargetOnly => output.target_only += 1,
            DifferenceKind::Changed => output.changed += 1,
        }
        let key = (output.differences.len() < MAX_DISPLAYED_ROWS)
            .then(|| row.key.iter().map(|value| DisplayValue::Text { value: value.to_string(), truncated: false }).collect());
        let mut candidates = output.job_candidates.as_mut().filter(|_| past_boundary && kind != DifferenceKind::TargetOnly);
        if let Some(candidates) = &mut candidates
            && candidates.rows.len() == MAX_JOB_CANDIDATES
        {
            candidates.truncated = true;
        }
        let candidates = candidates.filter(|candidates| !candidates.truncated);
        let mut transfer = (layouts.is_some() && kind != DifferenceKind::TargetOnly && (key.is_some() || candidates.is_some())).then_some(IndexedTransferRow {
            key: row.key,
            source_revision: row.revision,
            target_revision,
        });
        if let Some(key) = key {
            let display_transfer = if candidates.is_some() { transfer.clone() } else { transfer.take() };
            output.differences.push(RowDifference {
                kind,
                key,
                cells: Vec::new(),
                omitted_cells: 0,
                transfer: display_transfer.map(TransferSelection::Indexed),
            });
        } else {
            output.omitted += 1;
        }
        if let (Some(candidates), Some(transfer)) = (candidates, transfer) {
            candidates.rows.push(transfer);
        }
    }
    Ok(output)
}

fn matching_keys(source: &[DataColumn], source_keys: &[usize], target: &[DataColumn], target_keys: &[usize]) -> Result<Vec<String>, CompareError> {
    let keys = source_keys.iter().map(|&index| source[index].name.clone()).collect::<Vec<_>>();
    if keys.is_empty() || !keys.iter().map(String::as_str).eq(target_keys.iter().map(|&index| target[index].name.as_str())) {
        return Err(CompareError::DifferentPrimaryKey);
    }
    Ok(keys)
}

fn transfer_row(source: Option<&DataRow>, target: Option<&DataRow>) -> Option<TransferRow> {
    let (key, source_revision, target_revision) = match (source, target) {
        (Some(source), Some(target)) => (&source.key, Some(source.revision?), Some(target.revision?)),
        (Some(source), None) => (&source.key, Some(source.revision?), None),
        (None, Some(target)) => (&target.key, None, Some(target.revision?)),
        (None, None) => return None,
    };
    Some(TransferRow { key: key.clone(), source_revision, target_revision })
}

fn key_columns(columns: &[DataColumn]) -> Vec<usize> {
    let mut keys =
        columns.iter().enumerate().filter(|(_, column)| column.primary_key != 0).map(|(index, column)| (column.primary_key, index)).collect::<Vec<_>>();
    keys.sort_unstable();
    keys.into_iter().map(|(_, index)| index).collect()
}

fn compatible_columns(source: &[DataColumn], target: &[DataColumn]) -> Result<Vec<usize>, CompareError> {
    let right = target.iter().enumerate().map(|(index, column)| (column.name.as_str(), (index, column))).collect::<BTreeMap<_, _>>();
    if source.len() != target.len() || right.len() != target.len() {
        return Err(CompareError::DifferentColumns);
    }
    source
        .iter()
        .map(|column| {
            let &(index, other) = right.get(column.name.as_str()).ok_or(CompareError::DifferentColumns)?;
            if column.kind != other.kind || column.data_type != other.data_type {
                return Err(CompareError::IncompatibleColumn(column.name.clone()));
            }
            Ok(index)
        })
        .collect()
}

fn row_index(rows: &[DataRow]) -> Result<BTreeMap<&[Digest], &DataRow>, CompareError> {
    let index = rows.iter().map(|row| (row.key.as_slice(), row)).collect::<BTreeMap<_, _>>();
    if index.len() != rows.len() { Err(CompareError::DuplicateKey) } else { Ok(index) }
}

struct DisplayIndexes<'a> {
    source: &'a [usize],
    target: &'a [usize],
    columns: &'a [usize],
    source_columns: &'a [DataColumn],
}

impl DisplayIndexes<'_> {
    fn difference(&self, kind: DifferenceKind, before: Option<&DataRow>, after: Option<&DataRow>) -> Option<(RowDifference, usize)> {
        let (key_row, key_columns) = before.map(|row| (row, self.source)).or_else(|| after.map(|row| (row, self.target)))?;
        let key = key_columns.iter().map(|&index| key_row.cells[index].display.clone()).collect::<Vec<_>>();
        let mut bytes = key.iter().map(DisplayValue::display_bytes).sum::<usize>();
        let mut cells = Vec::new();
        let mut omitted_cells = 0;
        for (lhs, &rhs) in self.columns.iter().enumerate() {
            let column = &self.source_columns[lhs];
            if column.primary_key != 0 {
                continue;
            }
            let source = before.map(|row| &row.cells[lhs]);
            let target = after.map(|row| &row.cells[rhs]);
            if source.zip(target).is_some_and(|(source, target)| source.digest == target.digest) {
                continue;
            }
            if cells.len() == MAX_DISPLAYED_CELLS {
                omitted_cells += 1;
                continue;
            }
            let source = source.map(|cell| &cell.display);
            let target = target.map(|cell| &cell.display);
            bytes += column.name.len() + source.map_or(0, DisplayValue::display_bytes) + target.map_or(0, DisplayValue::display_bytes);
            cells.push(CellDifference { column: column.name.clone(), source: source.cloned(), target: target.cloned() });
        }
        Some((RowDifference { kind, key, cells, omitted_cells, transfer: None }, bytes))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        super::Engine,
        super::driver::data::{DataCell, DataKind},
        *,
    };

    fn digest(value: &str) -> Digest {
        serde_json::from_str(&format!("\"{value}\"")).unwrap()
    }

    fn cell(value: u32, display: DisplayValue) -> DataCell {
        DataCell { digest: digest(&format!("{value:064x}")), display }
    }

    fn text(value: &str, truncated: bool) -> DisplayValue {
        DisplayValue::Text { value: value.into(), truncated }
    }

    fn column(name: &str, data_type: &str, kind: DataKind, primary_key: usize) -> DataColumn {
        DataColumn { name: name.into(), data_type: data_type.into(), kind, primary_key }
    }

    #[test]
    fn paged_comparison_merges_tied_composite_keys_and_limits_the_sample() {
        let page = |values: Vec<(Vec<i64>, u32)>, through: Vec<i64>, has_more, reverse: bool| {
            let mut columns =
                vec![column("tenant", "bigint", DataKind::Integer, 1), column("id", "int", DataKind::Integer, 2), column("body", "text", DataKind::Text, 0)];
            if reverse {
                columns.reverse();
            }
            DataScanPage {
                columns,
                shape: digest(&"a".repeat(64)),
                layout_revision: None,
                through: Some(through.into_iter().map(KeyPart::Integer).collect()),
                has_more,
                rows: values
                    .into_iter()
                    .map(|(key, revision)| DataScanRow { key: key.into_iter().map(KeyPart::Integer).collect(), revision: digest(&format!("{revision:064x}")) })
                    .collect(),
            }
        };
        let mut source =
            [page(vec![(vec![-1, -2], 1), (vec![-1, 0], 1)], vec![9, 2], true, false), page(vec![(vec![9, 2], 2)], vec![9, 2], false, false)].into_iter();
        let mut target =
            [page(vec![(vec![-1, -2], 1), (vec![-1, 1], 3)], vec![9, 2], true, true), page(vec![(vec![9, 2], 4)], vec![9, 2], false, true)].into_iter();
        let mut source_calls = 0;
        let result = compare_paged(
            |cursor| {
                assert_eq!(cursor.is_some(), source_calls > 0);
                source_calls += 1;
                Ok::<_, CompareError>(source.next().expect("one requested source page"))
            },
            |_| Ok(target.next().expect("one requested target page")),
        )
        .unwrap();
        assert!(result.paged);
        assert!(!result.target_deletion_unverified);
        assert_eq!((result.source_only, result.target_only, result.changed, result.unchanged), (1, 1, 1, 1));
        assert_eq!(result.key_columns, ["tenant", "id"]);
        assert_eq!(
            result.differences.iter().map(|difference| difference.kind).collect::<Vec<_>>(),
            [DifferenceKind::SourceOnly, DifferenceKind::TargetOnly, DifferenceKind::Changed]
        );
        assert!(result.differences.iter().all(|difference| difference.cells.is_empty() && !difference.can_transfer()));

        let mut source_keys = (0..300).map(|value| (vec![0, value], 1));
        let result = compare_paged(
            |_| {
                let rows = source_keys.by_ref().take(100).collect::<Vec<_>>();
                let more = rows.last().is_some_and(|(key, _)| key[1] != 299);
                Ok::<_, CompareError>(page(rows, vec![0, 299], more, false))
            },
            |_| {
                let mut empty = page(Vec::new(), vec![0, 0], false, true);
                empty.through = None;
                Ok(empty)
            },
        )
        .unwrap();
        assert_eq!((result.source_only, result.differences.len(), result.omitted), (300, 200, 100));
    }

    fn job_page(rows: impl IntoIterator<Item = (i64, Digest)>, through: Option<i64>, has_more: bool, layout_revision: Option<Digest>) -> DataScanPage {
        DataScanPage {
            columns: vec![column("id", "bigint", DataKind::Integer, 1)],
            shape: digest(&"a".repeat(64)),
            layout_revision,
            through: through.map(|key| vec![KeyPart::Integer(key)]),
            has_more,
            rows: rows.into_iter().map(|(key, revision)| DataScanRow { key: vec![KeyPart::Integer(key)], revision }).collect(),
        }
    }

    #[test]
    fn paged_comparison_reads_both_peers_concurrently_at_shared_page_boundaries() {
        use std::{sync::mpsc, time::Duration};

        let revision = digest(&"b".repeat(64));
        let (source_started, await_source) = mpsc::channel();
        let (target_started, await_target) = mpsc::channel();
        let page = |continued| {
            let key = if continued { 2 } else { 1 };
            job_page([(key, revision)], Some(2), !continued, None)
        };
        let comparison = compare_paged(
            move |cursor| {
                source_started.send(()).unwrap();
                await_target.recv_timeout(Duration::from_secs(3)).unwrap();
                Ok::<_, CompareError>(page(cursor.is_some()))
            },
            move |cursor| {
                target_started.send(()).unwrap();
                await_source.recv_timeout(Duration::from_secs(3)).unwrap();
                Ok(page(cursor.is_some()))
            },
        )
        .unwrap();
        assert_eq!(comparison.unchanged, 2);
    }

    #[test]
    fn paged_job_resume_requires_a_source_boundary_and_excludes_it() {
        let revision = digest(&"b".repeat(64));
        let changed = digest(&"c".repeat(64));
        let source_layout = digest(&"d".repeat(64));
        let target_layout = digest(&"e".repeat(64));
        let hash_key = |key: &[KeyPart]| {
            let KeyPart::Integer(value) = key[0] else { panic!("expected integer fixture") };
            digest(&format!("{value:064x}"))
        };
        let compare_after = |boundary| {
            compare_paged_for_job(
                |_| Ok::<_, CompareError>(job_page([(1, revision), (2, revision), (4, revision)], Some(4), false, Some(source_layout))),
                |_| Ok(job_page([(2, revision), (3, revision), (4, changed)], Some(4), false, Some(target_layout))),
                Some(hash_key(&[KeyPart::Integer(boundary)])),
                hash_key,
            )
            .unwrap()
        };
        let result = compare_after(2);
        let job = result.job_candidates().unwrap();
        assert_eq!((job.source_layout, job.target_layout), (source_layout, target_layout));
        assert!(job.boundary_found);
        assert!(!job.truncated);
        assert_eq!(job.rows, [IndexedTransferRow { key: vec![KeyPart::Integer(4)], source_revision: revision, target_revision: Some(changed) }]);
        assert_eq!((result.source_only, result.target_only, result.changed, result.unchanged), (1, 1, 1, 1));

        // A target-only key cannot stand in for a removed source boundary.
        let missing = compare_after(3);
        let job = missing.job_candidates().unwrap();
        assert!(!job.boundary_found);
        assert!(job.rows.is_empty());
        assert_eq!(missing.differences, result.differences);

        // A boundary that is itself a difference is still excluded.
        let changed_boundary = compare_after(4);
        let job = changed_boundary.job_candidates().unwrap();
        assert!(job.boundary_found);
        assert!(job.rows.is_empty());
    }

    #[test]
    fn paged_job_candidates_keep_a_bounded_prefix_beyond_the_display() {
        let revision = digest(&"b".repeat(64));
        let layout = digest(&"c".repeat(64));
        let through = i64::try_from(MAX_JOB_CANDIDATES).unwrap();
        let mut keys = (0..=through).peekable();
        let result = compare_paged(
            |cursor| {
                let rows = keys.by_ref().take(128).map(|key| (key, revision)).collect::<Vec<_>>();
                Ok::<_, CompareError>(job_page(rows, Some(through), keys.peek().is_some(), cursor.is_none().then_some(layout)))
            },
            |_| Ok(job_page([], None, false, Some(layout))),
        )
        .unwrap();
        let job = result.job_candidates().unwrap();
        assert!(job.boundary_found && job.truncated);
        assert_eq!(job.rows.len(), MAX_JOB_CANDIDATES);
        assert_eq!(job.rows.first().unwrap().key, [KeyPart::Integer(0)]);
        assert_eq!(job.rows.last().unwrap().key, [KeyPart::Integer(through - 1)]);
        assert_eq!(result.source_only, MAX_JOB_CANDIDATES + 1);
        assert_eq!(result.differences.len(), MAX_DISPLAYED_ROWS);
    }

    fn snapshot(target_order: bool, mut rows: Vec<(u32, DataCell, DataCell)>) -> DataSnapshot {
        let id = column("id", "integer", DataKind::Integer, 1);
        let note = column("note", "text", DataKind::Text, 0);
        let bytes = column("bytes", "bytea", DataKind::Binary, 0);
        let columns = if target_order { vec![bytes, note, id] } else { vec![id, note, bytes] };
        let rows = rows
            .drain(..)
            .map(|(key, note, bytes)| {
                let id = cell(key, text(&key.to_string(), false));
                let key = vec![id.digest];
                let cells = if target_order { vec![bytes, note, id] } else { vec![id, note, bytes] };
                DataRow { key, revision: None, cells }
            })
            .collect::<Vec<_>>();
        DataSnapshot { engine: Engine::Postgres, layout_revision: None, deletion_supported: false, columns, rows }
    }

    #[test]
    fn table_data_compare_reorders_exact_columns_and_checks_full_digest_after_display_truncation() {
        let blob = || cell(203, DisplayValue::Blob { hex: "ff00".into(), truncated: false });
        let clipped = || text("same bounded preview", true);
        let target =
            snapshot(true, vec![(4, cell(204, text("extra", false)), blob()), (3, cell(208, DisplayValue::Null), blob()), (1, cell(102, clipped()), blob())]);
        let mut source =
            snapshot(false, vec![(3, cell(208, DisplayValue::Null), blob()), (2, cell(103, text("", false)), blob()), (1, cell(101, clipped()), blob())]);
        let report = compare(&source, &target).unwrap();
        assert_eq!(report.key_columns, ["id"]);
        assert_eq!((report.source_only, report.target_only, report.changed, report.unchanged, report.omitted), (1, 1, 1, 1, 0));
        assert_eq!(
            report.differences.iter().map(|row| row.kind).collect::<Vec<_>>(),
            [DifferenceKind::Changed, DifferenceKind::SourceOnly, DifferenceKind::TargetOnly]
        );
        assert_eq!(report.differences[0].cells, [CellDifference { column: "note".into(), source: Some(clipped()), target: Some(clipped()) }]);
        assert_eq!(report.differences[1].key, [text("2", false)]);
        assert_eq!(report.differences[2].key, [text("4", false)]);
        source.rows.reverse();
        assert_eq!(compare(&source, &target).unwrap(), report);
    }

    #[test]
    fn table_data_compare_refuses_different_types_and_key_metadata() {
        let source = snapshot(false, vec![]);
        let mut target = snapshot(true, vec![]);
        target.columns[1].data_type = "character varying(42)".into();
        assert_eq!(compare(&source, &target), Err(CompareError::IncompatibleColumn("note".into())));
        target.columns[2].primary_key = 0;
        assert_eq!(compare(&source, &target), Err(CompareError::DifferentPrimaryKey));
        target.engine = Engine::Mysql;
        assert_eq!(compare(&source, &target), Err(CompareError::DifferentEngine));
    }

    #[test]
    fn table_data_compare_counts_all_matches_and_caps_rows_and_cells() {
        let column_count = MAX_DISPLAYED_CELLS + 4;
        let columns =
            || (0..column_count).map(|index| column(&format!("column{index}"), "integer", DataKind::Integer, usize::from(index == 0))).collect::<Vec<_>>();
        let rows = (1..=MAX_DISPLAYED_ROWS + 1)
            .map(|key| {
                let cells = (0..column_count).map(|_| cell(key as u32, text(&key.to_string(), false))).collect::<Vec<_>>();
                DataRow { key: vec![cells[0].digest], revision: None, cells }
            })
            .collect();
        let source = DataSnapshot { engine: Engine::Postgres, layout_revision: None, deletion_supported: false, columns: columns(), rows };
        let target = DataSnapshot { engine: Engine::Postgres, layout_revision: None, deletion_supported: false, columns: columns(), rows: Vec::new() };
        let report = compare(&source, &target).unwrap();
        assert_eq!(report.source_only, MAX_DISPLAYED_ROWS + 1);
        assert_eq!(report.differences.len(), MAX_DISPLAYED_ROWS);
        assert_eq!(report.omitted, 1);
        assert_eq!(report.differences[0].cells.len(), MAX_DISPLAYED_CELLS);
        assert_eq!(report.differences[0].omitted_cells, 3);
    }

    #[test]
    fn transfer_selection_requires_exact_snapshots_and_allows_target_only_rows_for_supported_engines() {
        for engine in [Engine::Postgres, Engine::Mysql] {
            assert_transfer_selection(engine);
        }
    }

    fn assert_transfer_selection(engine: Engine) {
        let clipped = || text("same clipped label", true);
        let null = || cell(501, DisplayValue::Null);
        let mut source = snapshot(false, vec![(1, cell(101, clipped()), null()), (2, cell(102, clipped()), null())]);
        let mut target = snapshot(true, vec![(1, cell(201, clipped()), null()), (3, cell(203, clipped()), null())]);
        source.engine = engine;
        target.engine = engine;
        source.layout_revision = Some(digest(&"1".repeat(64)));
        target.deletion_supported = true;
        let without_target_layout = compare(&source, &target).unwrap();
        assert!(!without_target_layout.differences[2].can_transfer());
        assert!(!without_target_layout.target_deletion_unverified);
        assert!(matches!(without_target_layout.transfer_plan(&[2]), Err(TransferSelectionError::Unavailable)));

        target.layout_revision = Some(digest(&"2".repeat(64)));
        for (index, row) in source.rows.iter_mut().chain(&mut target.rows).enumerate() {
            row.revision = Some(digest(&format!("{:064x}", index + 10)));
        }
        let report = compare(&source, &target).unwrap();
        assert!(!report.target_deletion_unverified);
        assert!(report.differences[0].can_transfer());
        assert!(report.differences[1].can_transfer());
        assert!(report.differences[2].can_transfer());
        let plan = report.transfer_plan(&[2, 1, 0]).unwrap();
        assert_eq!((plan.inserted(), plan.updated(), plan.deleted()), (1, 1, 1));
        assert_eq!(plan.rows()[0].key, source.rows[0].key);
        assert_eq!(plan.rows()[0].source_revision, source.rows[0].revision);
        assert_eq!(plan.rows()[0].target_revision, target.rows[0].revision);
        assert_eq!(plan.rows()[1].source_revision, source.rows[1].revision);
        assert!(plan.rows()[1].target_revision.is_none());
        assert_eq!(plan.rows()[2].key, target.rows[1].key);
        assert!(plan.rows()[2].source_revision.is_none());
        assert_eq!(plan.rows()[2].target_revision, target.rows[1].revision);
        for invalid in [[0, 0], [0, usize::MAX]] {
            assert!(matches!(report.transfer_plan(&invalid), Err(TransferSelectionError::InvalidSelection)));
        }
        assert!(matches!(report.transfer_plan(&[]), Err(TransferSelectionError::Empty)));
        assert!(matches!(report.transfer_plan(&[0; MAX_DATA_TRANSFER_ROWS + 1]), Err(TransferSelectionError::TooMany)));

        source.deletion_supported = true;
        target.deletion_supported = false;
        let unsupported = compare(&source, &target).unwrap();
        assert_eq!(unsupported.target_only, 1);
        assert!(unsupported.target_deletion_unverified);
        assert!(!unsupported.differences[2].can_transfer());
        assert!(matches!(unsupported.transfer_plan(&[2]), Err(TransferSelectionError::InvalidSelection)));
        let copies = unsupported.transfer_plan(&[1, 0]).unwrap();
        assert_eq!((copies.inserted(), copies.updated(), copies.deleted()), (1, 1, 0));
        assert!(!compare(&target, &target).unwrap().target_deletion_unverified);
        target.layout_revision = None;
        assert!(!compare(&source, &target).unwrap().target_deletion_unverified);
        target.layout_revision = Some(digest(&"2".repeat(64)));
        target.deletion_supported = true;

        target.rows[1].cells[2].display = text("3", true);
        let clipped_key = compare(&source, &target).unwrap();
        assert!(!clipped_key.differences[2].can_transfer());
        assert!(matches!(clipped_key.transfer_plan(&[2]), Err(TransferSelectionError::InvalidSelection)));
        target.rows[1].cells[2].display = text("3", false);

        target.rows[1].revision = None;
        let weak = compare(&source, &target).unwrap();
        assert!(!weak.differences[2].can_transfer());
        assert!(matches!(weak.transfer_plan(&[2]), Err(TransferSelectionError::InvalidSelection)));
    }
}
