//! Exact schema metadata read from a single SQLite snapshot.

use std::collections::BTreeMap;
use std::path::Path;

use rusqlite::hooks::{AuthAction, AuthContext, Authorization, TransactionOperation};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, Row, Statement};

use super::{Error, MAX_OBJECTS, Relation, RelationKind, authorize_read, open_read_only, quote_identifier};

const MAX_ENTRIES: usize = 32_768;
const MAX_METADATA_BYTES: usize = 4 * 1024 * 1024;
const MALFORMED: Error = Error::InvalidSchema("SQLite returned incomplete or invalid schema metadata.");
const INVALID_UTF8: Error = Error::InvalidSchema("SQLite schema metadata contains invalid UTF-8.");

/// The user relations in a single main-schema snapshot.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SchemaInventory {
    pub relations: Vec<SchemaRelation>,
}

/// A table or view and its attached schema objects.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SchemaRelation {
    pub relation: Relation,
    /// Exact SQL as recorded in SQLite's schema.
    pub ddl: Option<String>,
    pub virtual_table: bool,
    pub without_rowid: bool,
    pub strict: bool,
    pub columns: Vec<SchemaColumn>,
    pub indexes: Vec<SchemaIndex>,
    pub foreign_keys: Vec<SchemaForeignKey>,
    pub triggers: Vec<SchemaTrigger>,
}

/// An exact column definition as reported by SQLite.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SchemaColumn {
    pub ordinal: u32,
    pub name: String,
    pub declared_type: String,
    pub not_null: bool,
    pub default_sql: Option<String>,
    /// The one-based primary key position, if declared.
    pub primary_key_order: Option<u32>,
    pub kind: SchemaColumnKind,
}

/// SQLite's visible, hidden and generated column modes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SchemaColumnKind {
    Normal,
    Hidden,
    GeneratedVirtual,
    GeneratedStored,
}

/// A named index and its ordered physical parts.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SchemaIndex {
    pub name: String,
    pub unique: bool,
    pub origin: SchemaIndexOrigin,
    pub partial: bool,
    /// Present for explicit indexes. Expression SQL and partial predicates
    /// are recorded here rather than reconstructed from pragma metadata.
    pub ddl: Option<String>,
    pub parts: Vec<SchemaIndexPart>,
}

/// How an SQLite index was created.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SchemaIndexOrigin {
    Created,
    Unique,
    PrimaryKey,
}

/// One key or auxiliary column from SQLite's index metadata.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SchemaIndexPart {
    pub ordinal: u32,
    pub kind: SchemaIndexPartKind,
    pub descending: bool,
    pub collation: Option<String>,
    pub key: bool,
}

/// A physical index part.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SchemaIndexPartKind {
    Column(String),
    RowId,
    Expression,
}

/// A foreign key, with actions and column pairs as SQLite reports them.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SchemaForeignKey {
    pub id: u32,
    pub target_table: String,
    pub on_update: String,
    pub on_delete: String,
    pub match_kind: String,
    pub columns: Vec<SchemaForeignKeyColumn>,
}

/// One ordered source-to-target mapping.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SchemaForeignKeyColumn {
    pub ordinal: u32,
    pub from: String,
    /// Absent when the reference uses the target's primary key implicitly.
    pub to: Option<String>,
}

/// A trigger definition attached to its exact table or view.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SchemaTrigger {
    pub name: String,
    pub ddl: String,
}

/// Read a SQLite schema without reading user rows. Call from a background task.
///
/// Internal tables and virtual-table shadows are omitted. The schema retains
/// up to 1,000 relations, 32,768 metadata entries and 4 MiB of exact text.
///
/// # Errors
/// Returns an error if required metadata is unavailable, invalid, or over the
/// inventory limits. A failed call returns no partial inventory.
pub fn sqlite_schema(path: &Path) -> Result<SchemaInventory, Error> {
    let mut connection = open_read_only(path)?;
    connection.authorizer(Some(authorize_schema))?;
    let transaction = connection.transaction()?;
    let mut statement = transaction.prepare(
        "SELECT name, type, sql FROM main.sqlite_schema
         WHERE type IN ('table', 'view') AND name NOT GLOB 'sqlite_*'
         ORDER BY name COLLATE BINARY",
    )?;
    let mut rows = statement.query([])?;
    let mut relations = Vec::new();
    let mut budget = Budget::default();
    while let Some(row) = rows.next()? {
        let name = required_text(row, 0)?;
        if name.len() > MAX_METADATA_BYTES {
            return Err(Error::SchemaLimit);
        }
        let properties = relation_properties(&transaction, name)?;
        if properties.kind == "shadow" {
            continue;
        }
        if relations.len() == usize::from(MAX_OBJECTS) {
            return Err(Error::SchemaLimit);
        }
        let kind = match (required_text(row, 1)?, properties.kind.as_str()) {
            ("table", "table" | "virtual") => RelationKind::Table,
            ("view", "view") => RelationKind::View,
            _ => return Err(MALFORMED),
        };
        budget.entry()?;
        let relation = Relation { name: budget.owned(name)?, kind };
        let ddl = budget.optional(row, 2)?;
        if ddl.is_none() {
            return Err(MALFORMED);
        }
        let columns = columns(&transaction, &relation, &mut budget)?;
        if u32::try_from(columns.len()).ok() != Some(properties.column_count) {
            return Err(MALFORMED);
        }
        let indexes = indexes(&transaction, &relation, &mut budget)?;
        let foreign_keys = foreign_keys(&transaction, &relation, &mut budget)?;
        let triggers = triggers(&transaction, &relation, &mut budget)?;
        relations.push(SchemaRelation {
            relation,
            ddl,
            virtual_table: properties.kind == "virtual",
            without_rowid: properties.without_rowid,
            strict: properties.strict,
            columns,
            indexes,
            foreign_keys,
            triggers,
        });
    }
    Ok(SchemaInventory { relations })
}

pub(super) fn authorize_schema(context: AuthContext<'_>) -> Authorization {
    match context.action {
        AuthAction::Pragma { pragma_name: "table_list" | "table_xinfo" | "index_list" | "index_xinfo" | "foreign_key_list", pragma_value: Some(_) }
            if context.database_name == Some("main") && context.accessor.is_none() =>
        {
            Authorization::Allow
        }
        AuthAction::Transaction { operation: TransactionOperation::Begin | TransactionOperation::Rollback } => Authorization::Allow,
        _ => authorize_read(context),
    }
}

/// Read the columns of one ordinary user table inside the caller's snapshot.
pub(super) fn transfer_columns(connection: &Connection, table: &str) -> Result<Vec<SchemaColumn>, Error> {
    let relation = Relation { name: table.to_owned(), kind: RelationKind::Table };
    super::require_relation(connection, &relation)?;
    let properties = relation_properties(connection, table)?;
    if properties.kind != "table" {
        return Err(Error::InvalidTransfer(crate::SqliteTransferIssue::UnsupportedTable));
    }
    let columns = columns(connection, &relation, &mut Budget::default())?;
    if usize::try_from(properties.column_count).ok() != Some(columns.len()) {
        return Err(MALFORMED);
    }
    Ok(columns)
}

struct RelationProperties {
    kind: String,
    column_count: u32,
    without_rowid: bool,
    strict: bool,
}

fn relation_properties(connection: &Connection, name: &str) -> Result<RelationProperties, Error> {
    let mut statement = pragma(connection, "table_list", name)?;
    let mut rows = statement.query([])?;
    let row = rows.next()?.ok_or(MALFORMED)?;
    if required_text(row, 0)? != "main" || required_text(row, 1)? != name {
        return Err(MALFORMED);
    }
    let properties = RelationProperties { kind: row.get(2)?, column_count: row.get(3)?, without_rowid: row.get(4)?, strict: row.get(5)? };
    if rows.next()?.is_some() {
        return Err(MALFORMED);
    }
    Ok(properties)
}

fn pragma<'connection>(connection: &'connection Connection, name: &str, object: &str) -> Result<Statement<'connection>, Error> {
    Ok(connection.prepare(&format!("PRAGMA main.{name}({})", quote_identifier(object)))?)
}

fn columns(connection: &Connection, relation: &Relation, budget: &mut Budget) -> Result<Vec<SchemaColumn>, Error> {
    let mut statement = pragma(connection, "table_xinfo", &relation.name)?;
    let mut rows = statement.query([])?;
    let mut result = Vec::new();
    while let Some(row) = rows.next()? {
        budget.entry()?;
        let primary_key_order = row.get::<_, u32>(5)?;
        let kind = match row.get::<_, u8>(6)? {
            0 => SchemaColumnKind::Normal,
            1 => SchemaColumnKind::Hidden,
            2 => SchemaColumnKind::GeneratedVirtual,
            3 => SchemaColumnKind::GeneratedStored,
            _ => return Err(MALFORMED),
        };
        result.push(SchemaColumn {
            ordinal: row.get(0)?,
            name: budget.required(row, 1)?,
            declared_type: budget.required(row, 2)?,
            not_null: row.get(3)?,
            default_sql: budget.optional(row, 4)?,
            primary_key_order: (primary_key_order != 0).then_some(primary_key_order),
            kind,
        });
    }
    if result.is_empty() {
        return Err(MALFORMED);
    }
    result.sort_unstable_by_key(|column| column.ordinal);
    Ok(result)
}

fn indexes(connection: &Connection, relation: &Relation, budget: &mut Budget) -> Result<Vec<SchemaIndex>, Error> {
    let mut statement = pragma(connection, "index_list", &relation.name)?;
    let mut rows = statement.query([])?;
    let mut ddl_statement =
        connection.prepare("SELECT sql FROM main.sqlite_schema WHERE type='index' AND tbl_name=?1 COLLATE BINARY AND name=?2 COLLATE BINARY")?;
    let mut result = Vec::new();
    while let Some(row) = rows.next()? {
        budget.entry()?;
        let name = budget.required(row, 1)?;
        let origin = match required_text(row, 3)? {
            "c" => SchemaIndexOrigin::Created,
            "u" => SchemaIndexOrigin::Unique,
            "pk" => SchemaIndexOrigin::PrimaryKey,
            _ => return Err(MALFORMED),
        };
        let ddl = {
            let mut ddl_rows = ddl_statement.query([&relation.name, &name])?;
            ddl_rows.next()?.map(|row| budget.optional(row, 0)).transpose()?.flatten()
        };
        if ddl.is_none() && origin == SchemaIndexOrigin::Created {
            return Err(MALFORMED);
        }
        let parts = index_parts(connection, &name, budget)?;
        result.push(SchemaIndex { name, unique: row.get(2)?, origin, partial: row.get(4)?, ddl, parts });
    }
    result.sort_unstable_by(|left, right| left.name.cmp(&right.name));
    Ok(result)
}

fn index_parts(connection: &Connection, index: &str, budget: &mut Budget) -> Result<Vec<SchemaIndexPart>, Error> {
    let mut statement = pragma(connection, "index_xinfo", index)?;
    let mut rows = statement.query([])?;
    let mut result = Vec::new();
    while let Some(row) = rows.next()? {
        budget.entry()?;
        let kind = match row.get::<_, i32>(1)? {
            -2 => SchemaIndexPartKind::Expression,
            -1 => SchemaIndexPartKind::RowId,
            0.. => SchemaIndexPartKind::Column(budget.required(row, 2)?),
            _ => return Err(MALFORMED),
        };
        result.push(SchemaIndexPart { ordinal: row.get(0)?, kind, descending: row.get(3)?, collation: budget.optional(row, 4)?, key: row.get(5)? });
    }
    if result.is_empty() {
        return Err(MALFORMED);
    }
    result.sort_unstable_by_key(|part| part.ordinal);
    Ok(result)
}

fn foreign_keys(connection: &Connection, relation: &Relation, budget: &mut Budget) -> Result<Vec<SchemaForeignKey>, Error> {
    let mut statement = pragma(connection, "foreign_key_list", &relation.name)?;
    let mut rows = statement.query([])?;
    let mut keys = BTreeMap::new();
    while let Some(row) = rows.next()? {
        budget.entry()?;
        let id = row.get(0)?;
        let key = match keys.entry(id) {
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) => {
                budget.entry()?;
                entry.insert(SchemaForeignKey {
                    id,
                    target_table: budget.required(row, 2)?,
                    on_update: budget.required(row, 5)?,
                    on_delete: budget.required(row, 6)?,
                    match_kind: budget.required(row, 7)?,
                    columns: Vec::new(),
                })
            }
        };
        key.columns.push(SchemaForeignKeyColumn { ordinal: row.get(1)?, from: budget.required(row, 3)?, to: budget.optional(row, 4)? });
    }
    for key in keys.values_mut() {
        key.columns.sort_unstable_by_key(|column| column.ordinal);
    }
    Ok(keys.into_values().collect())
}

fn triggers(connection: &Connection, relation: &Relation, budget: &mut Budget) -> Result<Vec<SchemaTrigger>, Error> {
    let mut statement =
        connection.prepare("SELECT name, sql FROM main.sqlite_schema WHERE type='trigger' AND tbl_name=? COLLATE BINARY ORDER BY name COLLATE BINARY")?;
    let mut rows = statement.query([&relation.name])?;
    let mut result = Vec::new();
    while let Some(row) = rows.next()? {
        budget.entry()?;
        result.push(SchemaTrigger { name: budget.required(row, 0)?, ddl: budget.required(row, 1)? });
    }
    Ok(result)
}

fn optional_text<'row>(row: &'row Row<'_>, index: usize) -> Result<Option<&'row str>, Error> {
    match row.get_ref(index)? {
        ValueRef::Null => Ok(None),
        ValueRef::Text(value) => std::str::from_utf8(value).map(Some).map_err(|_| INVALID_UTF8),
        _ => Err(MALFORMED),
    }
}

fn required_text<'row>(row: &'row Row<'_>, index: usize) -> Result<&'row str, Error> {
    optional_text(row, index)?.ok_or(MALFORMED)
}

#[derive(Default)]
struct Budget {
    entries: usize,
    bytes: usize,
}

impl Budget {
    fn entry(&mut self) -> Result<(), Error> {
        if self.entries == MAX_ENTRIES {
            return Err(Error::SchemaLimit);
        }
        self.entries += 1;
        Ok(())
    }

    fn owned(&mut self, value: &str) -> Result<String, Error> {
        if value.len() > MAX_METADATA_BYTES - self.bytes {
            return Err(Error::SchemaLimit);
        }
        self.bytes += value.len();
        Ok(value.to_owned())
    }

    fn required(&mut self, row: &Row<'_>, index: usize) -> Result<String, Error> {
        self.owned(required_text(row, index)?)
    }

    fn optional(&mut self, row: &Row<'_>, index: usize) -> Result<Option<String>, Error> {
        optional_text(row, index)?.map(|value| self.owned(value)).transpose()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inventory_preserves_exact_sql_columns_relationships_and_index_parts() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let connection = Connection::open(file.path()).unwrap();
        connection
            .execute_batch(
                r#"CREATE TABLE "base ""table""" (
                    "code name" TEXT, tier INT, PRIMARY KEY(tier, "code name")
                ) WITHOUT ROWID, STRICT;
                CREATE TABLE "child.table" (
                    id INTEGER PRIMARY KEY, category TEXT DEFAULT ('référence' || '-x'),
                    tier INT, code TEXT, implicit_tier INT, implicit_code TEXT,
                    folded TEXT GENERATED ALWAYS AS (lower(category)) VIRTUAL,
                    stored TEXT GENERATED ALWAYS AS (upper(category)) STORED,
                    FOREIGN KEY(tier, code) REFERENCES "base ""table"""(tier, "code name")
                        ON UPDATE CASCADE ON DELETE SET NULL DEFERRABLE INITIALLY DEFERRED,
                    FOREIGN KEY(implicit_tier, implicit_code) REFERENCES "base ""table"""
                );
                CREATE UNIQUE INDEX "named ""index""" ON "child.table"(lower(category) DESC, code COLLATE NOCASE)
                    WHERE category IS NOT NULL;
                CREATE VIEW "current report" AS SELECT id, category AS "report label" FROM "child.table";
                CREATE TRIGGER "after ""change""" AFTER UPDATE OF category ON "child.table" BEGIN SELECT new.category; END;
                CREATE TRIGGER view_update INSTEAD OF UPDATE ON "current report" BEGIN
                    UPDATE "child.table" SET category=NEW."report label" WHERE id=OLD.id;
                END;
                "#,
            )
            .unwrap();
        let inventory = sqlite_schema(file.path()).unwrap();
        assert_eq!(
            inventory.relations.iter().map(|entry| entry.relation.name.as_str()).collect::<Vec<_>>(),
            [r#"base "table""#, "child.table", "current report"]
        );
        let parent = &inventory.relations[0];
        assert!(parent.without_rowid && parent.strict && !parent.virtual_table);
        assert_eq!(parent.columns.iter().map(|column| column.primary_key_order).collect::<Vec<_>>(), [Some(2), Some(1)]);
        assert_eq!(parent.indexes[0].origin, SchemaIndexOrigin::PrimaryKey);
        assert!(parent.indexes[0].ddl.is_none());

        let child = &inventory.relations[1];
        assert_eq!(child.ddl, connection.query_row("SELECT sql FROM sqlite_schema WHERE name='child.table'", [], |row| row.get(0)).unwrap());
        assert!(child.ddl.as_deref().unwrap().contains("DEFERRABLE INITIALLY DEFERRED"));
        assert_eq!(child.columns[1].default_sql.as_deref(), Some("'référence' || '-x'"));
        assert_eq!(child.columns[6].kind, SchemaColumnKind::GeneratedVirtual);
        assert_eq!(child.columns[7].kind, SchemaColumnKind::GeneratedStored);
        let [index] = child.indexes.as_slice() else { panic!("expected one explicit index") };
        assert_eq!(index.name, r#"named "index""#);
        assert_eq!(index.origin, SchemaIndexOrigin::Created);
        assert!(index.unique && index.partial);
        assert!(index.ddl.as_deref().unwrap().contains("WHERE category IS NOT NULL"));
        assert!(index.parts[0].descending && index.parts[0].key);
        assert_eq!(index.parts[0].kind, SchemaIndexPartKind::Expression);
        assert_eq!(index.parts[1].kind, SchemaIndexPartKind::Column("code".into()));
        assert_eq!(index.parts[1].collation.as_deref(), Some("NOCASE"));
        assert_eq!(index.parts[2].kind, SchemaIndexPartKind::RowId);
        assert!(!index.parts[2].key);

        let explicit = child.foreign_keys.iter().find(|key| key.on_update == "CASCADE").unwrap();
        assert_eq!(explicit.target_table, r#"base "table""#);
        assert_eq!(explicit.on_delete, "SET NULL");
        assert_eq!(
            explicit.columns,
            [
                SchemaForeignKeyColumn { ordinal: 0, from: "tier".into(), to: Some("tier".into()) },
                SchemaForeignKeyColumn { ordinal: 1, from: "code".into(), to: Some("code name".into()) },
            ]
        );
        let implicit = child.foreign_keys.iter().find(|key| key.on_update == "NO ACTION").unwrap();
        assert_eq!(implicit.columns[0], SchemaForeignKeyColumn { ordinal: 0, from: "implicit_tier".into(), to: None });
        assert_eq!(child.triggers[0].name, r#"after "change""#);
        assert!(child.triggers[0].ddl.contains("SELECT new.category"));

        let view = &inventory.relations[2];
        assert_eq!(view.relation.kind, RelationKind::View);
        assert_eq!(view.columns[1].name, "report label");
        assert_eq!(view.triggers[0].name, "view_update");
        assert!(view.triggers[0].ddl.contains("INSTEAD OF UPDATE"));
    }

    #[test]
    fn inventory_lists_hidden_virtual_columns_and_omits_shadow_tables() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let connection = Connection::open(file.path()).unwrap();
        connection.execute_batch("CREATE VIRTUAL TABLE documents USING fts5(body)").unwrap();
        let inventory = sqlite_schema(file.path()).unwrap();
        let [relation] = inventory.relations.as_slice() else { panic!("expected one user virtual table") };
        assert!(relation.virtual_table);
        assert_eq!(relation.relation.name, "documents");
        assert_eq!(relation.columns[0].name, "body");
        assert_eq!(relation.columns[0].kind, SchemaColumnKind::Normal);
        assert_eq!(relation.columns[1].name, "documents");
        assert_eq!(relation.columns[1].kind, SchemaColumnKind::Hidden);
    }

    #[test]
    fn inventory_refuses_oversized_or_unresolved_schema_instead_of_returning_a_partial_snapshot() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let connection = Connection::open(file.path()).unwrap();
        connection.execute_batch("CREATE TABLE first_relation (id INT)").unwrap();
        connection.execute_batch("CREATE VIEW unresolved AS SELECT id FROM missing_relation").unwrap();
        assert!(sqlite_schema(file.path()).is_err());
        connection.execute_batch("DROP VIEW unresolved").unwrap();
        connection.execute_batch(&format!("CREATE VIEW huge AS SELECT '{}' AS payload", "x".repeat(MAX_METADATA_BYTES))).unwrap();
        assert!(matches!(sqlite_schema(file.path()), Err(Error::SchemaLimit)));
    }
}
