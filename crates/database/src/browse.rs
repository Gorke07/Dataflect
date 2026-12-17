//! Bounded previews of SQLite relations with native filtering and sorting.

use std::fmt::Write as _;
use std::path::Path;

use rusqlite::hooks::{AuthAction, AuthContext, Authorization, TransactionOperation};
use rusqlite::{Connection, ToSql, Transaction, params_from_iter};

use super::{
    Error, InspectablePreview, MAX_SQL_BYTES, Preview, QUERY_TIMEOUT, Relation, RelationKind, RetainedCells, authorize_read, collect_preview, name_deadline,
    open_read_only, quote_identifier, require_relation, validate_preview_sql,
};

/// Maximum number of rows returned for one relation page.
pub const DEFAULT_RELATION_PAGE_SIZE: usize = 100;
/// Largest accepted zero-based page index.
pub const MAX_RELATION_PAGE: u32 = 1_000_000;
/// Maximum size of a literal filter value in UTF-8 bytes.
pub const MAX_RELATION_FILTER_BYTES: usize = 256;
/// Maximum number of literal filters combined with AND.
pub const MAX_RELATION_FILTERS: usize = 5;
/// Maximum number of explicit sort keys, in priority order.
pub const MAX_RELATION_SORTS: usize = 5;

/// The requested zero-based relation page, conjunctive filters, and ordered sort keys.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BrowseRequest {
    pub page: u32,
    pub search: Option<String>,
    pub filters: Vec<BrowseFilter>,
    pub sorts: Vec<BrowseSort>,
}

/// Match a literal substring in a column's SQLite text representation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BrowseFilter {
    pub column: String,
    pub value: String,
}

/// Order rows using the given SQLite column.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BrowseSort {
    pub column: String,
    pub direction: SortDirection,
}

/// The direction of a column sort.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortDirection {
    Ascending,
    Descending,
}

struct BrowseColumn {
    name: String,
    primary_key_rank: i64,
    visible: bool,
}

/// Read one bounded page of a table or view. Call from a background task.
///
/// Filters are literal and case-insensitive for ASCII as defined by SQLite.
/// Tables use the primary key and available rowid to break ties. Views and
/// relations without a usable unique key may have ties across page requests.
/// Changes to the database can move rows between page requests.
///
/// # Errors
///
/// Returns an error for an unavailable relation or column, invalid filter or
/// page index, or an SQLite error during metadata lookup or query execution.
pub fn sqlite_relation_page(path: &Path, relation: &Relation, request: &BrowseRequest) -> Result<Preview, Error> {
    relation_page(path, relation, request, None)
}

/// Read one relation page while retaining bounded exact cell values.
/// Call from a background task.
///
/// # Errors
/// Returns the same errors as [sqlite_relation_page].
pub fn sqlite_inspectable_relation_page(path: &Path, relation: &Relation, request: &BrowseRequest) -> Result<InspectablePreview, Error> {
    InspectablePreview::capture(|exact| relation_page(path, relation, request, Some(exact)))
}

fn relation_page(path: &Path, relation: &Relation, request: &BrowseRequest, exact: Option<&mut RetainedCells>) -> Result<Preview, Error> {
    name_deadline(relation_page_until_deadline(path, relation, request, exact), QUERY_TIMEOUT)
}

fn relation_page_until_deadline(path: &Path, relation: &Relation, request: &BrowseRequest, exact: Option<&mut RetainedCells>) -> Result<Preview, Error> {
    let offset = request
        .page
        .checked_mul(DEFAULT_RELATION_PAGE_SIZE as u32)
        .filter(|_| request.page <= MAX_RELATION_PAGE)
        .ok_or(Error::InvalidBrowse("The SQLite page number is out of range."))?;
    let mut connection = open_read_only(path)?;
    let transaction = browse_transaction(&mut connection)?;
    let (mut sql, mut params) = relation_query(&transaction, relation, request)?;
    sql.push_str(" LIMIT ? OFFSET ?");
    validate_preview_sql(&sql)?;
    let mut statement = transaction.prepare(&sql)?;
    let count = DEFAULT_RELATION_PAGE_SIZE as i64 + 1;
    let offset = i64::from(offset);
    params.extend([&count as &dyn ToSql, &offset]);
    collect_preview(&mut statement, params_from_iter(params), DEFAULT_RELATION_PAGE_SIZE, exact)
}

pub(super) fn browse_transaction(connection: &mut Connection) -> Result<Transaction<'_>, Error> {
    connection.authorizer(Some(authorize_browse))?;
    Ok(connection.transaction()?)
}

pub(super) fn relation_query<'request>(
    transaction: &Transaction<'_>,
    relation: &Relation,
    request: &'request BrowseRequest,
) -> Result<(String, Vec<&'request dyn ToSql>), Error> {
    if relation.name.len() > MAX_SQL_BYTES || relation.name.contains('\0') {
        return Err(Error::RelationUnavailable);
    }
    if request.filters.len() > MAX_RELATION_FILTERS || request.sorts.len() > MAX_RELATION_SORTS {
        return Err(Error::InvalidBrowse("A SQLite preview supports up to five filters and five sort columns."));
    }
    if request.filters.iter().any(|filter| filter.value.is_empty() || filter.value.len() > MAX_RELATION_FILTER_BYTES || filter.value.contains('\0')) {
        return Err(Error::InvalidBrowse("Enter a nonempty filter value of up to 256 UTF-8 bytes without NUL characters."));
    }
    let name = quote_identifier(&relation.name);
    require_relation(transaction, relation)?;
    let columns = browse_columns(transaction, &name)?;
    let visible = |name: &str| columns.iter().any(|column| column.visible && column.name == name);
    let mut sql = format!("SELECT r.* FROM main.{name} AS r");
    let mut params: Vec<&dyn ToSql> = Vec::with_capacity(request.filters.len() + 1);
    if let Some(term) = &request.search {
        if term.is_empty() || term.len() > MAX_RELATION_FILTER_BYTES || term.contains('\0') {
            return Err(Error::InvalidBrowse("Enter a nonempty search value of up to 256 UTF-8 bytes without NUL characters."));
        }
        let matches: Vec<_> = columns
            .iter()
            .filter(|column| column.visible)
            .map(|column| format!("instr(lower(CAST(r.{} AS TEXT)), lower(?1)) > 0", quote_identifier(&column.name)))
            .collect();
        if matches.is_empty() {
            return Err(Error::InvalidBrowse("The relation has no searchable columns."));
        }
        write!(&mut sql, " WHERE 1 IN ({})", matches.join(", ")).expect("writing SQL into a string cannot fail");
        params.push(term);
    }
    for filter in &request.filters {
        if !visible(&filter.column) {
            return Err(Error::InvalidBrowse("The SQLite filter column is no longer available."));
        }
        let column = quote_identifier(&filter.column);
        let conjunction = if params.is_empty() { "WHERE" } else { "AND" };
        write!(&mut sql, " {conjunction} instr(lower(CAST(r.{column} AS TEXT)), lower(?)) > 0").expect("writing SQL into a string cannot fail");
        params.push(&filter.value);
    }
    let mut order = Vec::new();
    for (position, sort) in request.sorts.iter().enumerate() {
        if !visible(&sort.column) {
            return Err(Error::InvalidBrowse("The SQLite sort column is no longer available."));
        }
        if request.sorts[..position].iter().any(|earlier| earlier.column == sort.column) {
            return Err(Error::InvalidBrowse("Choose each SQLite sort column only once."));
        }
        let direction = match sort.direction {
            SortDirection::Ascending => "ASC",
            SortDirection::Descending => "DESC",
        };
        order.push(format!("r.{} {direction}", quote_identifier(&sort.column)));
    }
    if relation.kind == RelationKind::Table {
        let mut primary_key: Vec<_> = columns.iter().filter(|column| column.primary_key_rank > 0).collect();
        primary_key.sort_by_key(|column| column.primary_key_rank);
        order.extend(primary_key.into_iter().map(|column| format!("r.{} COLLATE BINARY ASC", quote_identifier(&column.name))));
        if let Some(rowid) = available_rowid(transaction, &name, &columns)? {
            order.push(format!("r.{rowid} ASC"));
        }
    }
    if !order.is_empty() {
        sql.push_str(" ORDER BY ");
        sql.push_str(&order.join(", "));
    }
    Ok((sql, params))
}

fn authorize_browse(context: AuthContext<'_>) -> Authorization {
    match context.action {
        AuthAction::Pragma { pragma_name: "table_xinfo" | "table_list", pragma_value: Some(_) }
            if context.database_name == Some("main") && context.accessor.is_none() =>
        {
            Authorization::Allow
        }
        AuthAction::Transaction { operation: TransactionOperation::Begin | TransactionOperation::Rollback } => Authorization::Allow,
        _ => authorize_read(context),
    }
}

fn browse_columns(connection: &Connection, name: &str) -> Result<Vec<BrowseColumn>, Error> {
    let mut statement = connection.prepare(&format!("PRAGMA main.table_xinfo({name})"))?;
    let columns = statement
        .query_map([], |row| Ok(BrowseColumn { name: row.get(1)?, primary_key_rank: row.get(5)?, visible: row.get::<_, i64>(6)? != 1 }))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(columns)
}

fn available_rowid(connection: &Connection, name: &str, columns: &[BrowseColumn]) -> Result<Option<&'static str>, Error> {
    let alias = ["rowid", "_rowid_", "oid"].into_iter().find(|alias| columns.iter().all(|column| !column.name.eq_ignore_ascii_case(alias)));
    let Some(alias) = alias else { return Ok(None) };
    let rowid_table =
        connection.query_row(&format!("PRAGMA main.table_list({name})"), [], |row| Ok(row.get::<_, String>(2)? == "table" && row.get::<_, i64>(4)? == 0))?;
    Ok(rowid_table.then_some(alias))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Cell;

    #[test]
    fn row_search_matches_any_column_before_pagination_and_combines_with_filters() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let connection = Connection::open(file.path()).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE items (id INTEGER PRIMARY KEY, label TEXT, note TEXT, status TEXT);
                 WITH RECURSIVE seq(n) AS (VALUES (1) UNION ALL SELECT n+1 FROM seq WHERE n<105)
                 INSERT INTO items SELECT n, 'ordinary', NULL, 'open' FROM seq;
                 INSERT INTO items VALUES (106, NULL, 'Needle%_', 'open'), (107, 'needle%_', NULL, 'open'),
                 (108, 'needleXX', NULL, 'open'), (109, 'needle%_', NULL, 'closed');",
            )
            .unwrap();
        let relation = Relation { name: "items".into(), kind: RelationKind::Table };
        let request = BrowseRequest {
            search: Some("NEEDLE%_".into()),
            filters: vec![BrowseFilter { column: "status".into(), value: "open".into() }],
            sorts: vec![BrowseSort { column: "id".into(), direction: SortDirection::Descending }],
            ..BrowseRequest::default()
        };
        let preview = sqlite_relation_page(file.path(), &relation, &request).unwrap();
        assert_eq!(preview.rows.iter().map(|row| &row[0]).collect::<Vec<_>>(), [&Cell::Integer(107), &Cell::Integer(106)]);
        assert!(!preview.more_rows);
    }

    #[test]
    fn relation_pages_sort_ties_by_composite_key_and_report_remaining_rows() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let connection = Connection::open(file.path()).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE items (warehouse INTEGER, item INTEGER, score INTEGER, PRIMARY KEY (warehouse, item)) WITHOUT ROWID;
                 WITH RECURSIVE seq(n) AS (VALUES (205) UNION ALL SELECT n - 1 FROM seq WHERE n > 1)
                 INSERT INTO items SELECT (n - 1) / 50, n, n % 2 FROM seq;",
            )
            .unwrap();
        let relation = Relation { name: "items".into(), kind: RelationKind::Table };
        let options = BrowseRequest { sorts: vec![BrowseSort { column: "score".into(), direction: SortDirection::Descending }], ..BrowseRequest::default() };
        let first = sqlite_relation_page(file.path(), &relation, &options).unwrap();
        assert_eq!(first.rows.len(), DEFAULT_RELATION_PAGE_SIZE);
        assert!(first.more_rows);
        assert_eq!(first.rows[0], [Cell::Integer(0), Cell::Integer(1), Cell::Integer(1)]);
        assert_eq!(first.rows[99][1], Cell::Integer(199));
        let second = sqlite_relation_page(file.path(), &relation, &BrowseRequest { page: 1, ..options.clone() }).unwrap();
        assert!(second.more_rows);
        assert_eq!(second.rows[0][1], Cell::Integer(201));
        assert_eq!(second.rows[3][1], Cell::Integer(2));
        let final_page = sqlite_relation_page(file.path(), &relation, &BrowseRequest { page: 2, ..options }).unwrap();
        assert_eq!(final_page.rows.len(), 5);
        assert_eq!(final_page.rows[4][1], Cell::Integer(204));
        assert!(!final_page.more_rows);
    }

    #[test]
    fn multiple_filters_and_ordered_sorts_compose_across_pages() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let connection = Connection::open(file.path()).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE items (id INTEGER PRIMARY KEY, zone TEXT, note TEXT, score INTEGER, rank INTEGER);
                 WITH RECURSIVE seq(n) AS (VALUES (151) UNION ALL SELECT n - 1 FROM seq WHERE n > 0)
                 INSERT INTO items
                 SELECT n, CASE WHEN n=0 THEN 'archived' ELSE 'East' END,
                     CASE WHEN n=151 THEN 'ordinary' ELSE 'A%_ Needle' END,
                     n % 2, n % 3 FROM seq;",
            )
            .unwrap();
        let relation = Relation { name: "items".into(), kind: RelationKind::Table };
        let options = BrowseRequest {
            filters: vec![BrowseFilter { column: "zone".into(), value: "EAST".into() }, BrowseFilter { column: "note".into(), value: "%_ needle".into() }],
            sorts: vec![
                BrowseSort { column: "score".into(), direction: SortDirection::Descending },
                BrowseSort { column: "rank".into(), direction: SortDirection::Ascending },
            ],
            ..BrowseRequest::default()
        };
        let first = sqlite_relation_page(file.path(), &relation, &options).unwrap();
        let second = sqlite_relation_page(file.path(), &relation, &BrowseRequest { page: 1, ..options.clone() }).unwrap();
        assert_eq!(first.rows.len(), 100);
        assert!(first.more_rows);
        assert_eq!(second.rows.len(), 50);
        assert!(!second.more_rows);
        let mut expected: Vec<_> = (1_i64..=150).collect();
        expected.sort_by_key(|n| (std::cmp::Reverse(n % 2), n % 3, *n));
        assert!(first.rows.iter().chain(&second.rows).zip(expected).all(|(row, id)| row[0] == Cell::Integer(id)));

        let mut invalid = options.clone();
        invalid.filters[1].column = "missing".into();
        assert!(matches!(sqlite_relation_page(file.path(), &relation, &invalid), Err(Error::InvalidBrowse(_))));
        let mut invalid = options.clone();
        invalid.filters.resize(MAX_RELATION_FILTERS + 1, options.filters[0].clone());
        assert!(matches!(sqlite_relation_page(file.path(), &relation, &invalid), Err(Error::InvalidBrowse(_))));
        let mut invalid = options.clone();
        invalid.sorts.push(options.sorts[0].clone());
        assert!(matches!(sqlite_relation_page(file.path(), &relation, &invalid), Err(Error::InvalidBrowse(_))));
        invalid.sorts.resize(MAX_RELATION_SORTS + 1, options.sorts[0].clone());
        assert!(matches!(sqlite_relation_page(file.path(), &relation, &invalid), Err(Error::InvalidBrowse(_))));
    }

    #[test]
    fn relation_pages_quote_identifiers_and_bind_literal_filters() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let connection = Connection::open(file.path()).unwrap();
        connection
            .execute_batch(
                r#"CREATE TABLE "orders ""Q"";--" (rowid INT, "customer ""label""" TEXT);
                   INSERT INTO "orders ""Q"";--" VALUES (3, 'A%_ Needle'), (2, 'Axy Needle'), (1, 'A%_ needle');
                   CREATE VIEW "orders view" AS SELECT * FROM "orders ""Q"";--";"#,
            )
            .unwrap();
        let table = Relation { name: r#"orders "Q";--"#.into(), kind: RelationKind::Table };
        let request =
            BrowseRequest { filters: vec![BrowseFilter { column: r#"customer "label""#.into(), value: "%_ NEEDLE".into() }], ..BrowseRequest::default() };
        let results = sqlite_relation_page(file.path(), &table, &request).unwrap();
        assert_eq!(results.columns, ["rowid", r#"customer "label""#]);
        assert_eq!(results.rows.iter().map(|row| &row[0]).collect::<Vec<_>>(), [&Cell::Integer(3), &Cell::Integer(1)]);
        let view = Relation { name: "orders view".into(), kind: RelationKind::View };
        let results = sqlite_relation_page(
            file.path(),
            &view,
            &BrowseRequest { sorts: vec![BrowseSort { column: "rowid".into(), direction: SortDirection::Ascending }], ..request },
        )
        .unwrap();
        assert_eq!(results.rows.iter().map(|row| &row[0]).collect::<Vec<_>>(), [&Cell::Integer(1), &Cell::Integer(3)]);
        assert!(matches!(
            sqlite_relation_page(file.path(), &table, &BrowseRequest { page: u32::MAX, ..BrowseRequest::default() }),
            Err(Error::InvalidBrowse(_))
        ));
        let wrong_case = BrowseFilter { column: "ROWID".into(), value: "2".into() };
        let quote_escape = BrowseFilter { column: r#"customer "label""#.into(), value: "' OR 1=1 --".into() };
        assert!(matches!(
            sqlite_relation_page(file.path(), &table, &BrowseRequest { filters: vec![wrong_case], ..BrowseRequest::default() }),
            Err(Error::InvalidBrowse(_))
        ));
        let empty = sqlite_relation_page(file.path(), &table, &BrowseRequest { filters: vec![quote_escape], ..BrowseRequest::default() }).unwrap();
        assert!(empty.rows.is_empty() && !empty.more_rows);
        assert!(matches!(
            sqlite_relation_page(file.path(), &Relation { kind: RelationKind::View, ..table }, &BrowseRequest::default()),
            Err(Error::RelationUnavailable)
        ));
    }
}
