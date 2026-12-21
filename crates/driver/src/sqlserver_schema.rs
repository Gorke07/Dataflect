//! `native-schema-snapshot` for SQL Server: the tables and views of one schema with their columns, primary keys and
//! foreign keys, and a digest of every other definition (indexes, constraints, triggers, view text and table
//! storage) as facets, so that two snapshots differ whenever their schemas do.
//!
//! SQL Server reads its catalog without a consistent snapshot, so the object list with each object's last change is
//! read before and after the rest; a schema that changed in between is refused. A definition the login may not see is
//! an empty facet and a limitation on its table. The snapshot is complete when the login has `VIEW DEFINITION` on the
//! database and `SELECT` on every relation.

use std::collections::{BTreeMap, HashMap};

use serde_json::json;
use sha2::{Digest, Sha256};

use crate::browse::Object;
use crate::issue::Issue;
use crate::schema::{AppendColumn, AppendProof, Column, ColumnPair, ForeignKey, Snapshot, Table};
use crate::source::Source;
use crate::sqlserver::{Failure, flag, int, nullable_text, relationship_action, rows, valid_identifier};
use crate::tds::{self, Param, Value};

const SCHEMA_FILTER: &str = "CONVERT(varbinary(256),s.name)=CONVERT(varbinary(256),@schema)";

fn failed() -> Failure {
    Failure::Issue(Issue::Failed)
}

fn text(value: &Value) -> Result<String, Failure> {
    nullable_text(value)?.ok_or_else(failed)
}

fn digest(value: &serde_json::Value) -> Result<String, Failure> {
    let encoded = crate::json::go_encode(value).map_err(|_| failed())?;
    Ok(Sha256::digest(encoded.as_bytes()).iter().map(|byte| format!("{byte:02x}")).collect())
}

/// The relations of the schema with each one's last change, in name order.
fn objects_sql() -> String {
    format!(
        "SELECT TOP ({}) o.object_id,o.name,o.type,CONVERT(varchar(33),o.modify_date,126),
	CAST(CASE WHEN HAS_PERMS_BY_NAME(QUOTENAME(s.name)+N'.'+QUOTENAME(o.name),'OBJECT','SELECT')=1 THEN 1 ELSE 0 END AS bit)
	FROM sys.objects AS o JOIN sys.schemas AS s ON s.schema_id=o.schema_id
	WHERE o.type IN ('U','V') AND o.is_ms_shipped=0 AND {SCHEMA_FILTER}
	ORDER BY CONVERT(varbinary(256),o.name)",
        crate::browse::OBJECT_LIMIT + 1
    )
}

const RELATIONS: &str = "SELECT o.object_id FROM sys.objects AS o JOIN sys.schemas AS s ON s.schema_id=o.schema_id
	WHERE o.type IN ('U','V') AND o.is_ms_shipped=0 AND CONVERT(varbinary(256),s.name)=CONVERT(varbinary(256),@schema)";

fn columns_sql() -> String {
    format!(
        "SELECT c.object_id,c.column_id,c.name,t.name,CAST(t.is_user_defined AS bit),SCHEMA_NAME(t.schema_id),TYPE_NAME(c.system_type_id),
	c.max_length,c.precision,c.scale,c.is_nullable,c.is_identity,c.is_computed,c.is_sparse,c.is_rowguidcol,c.collation_name,
	OBJECT_DEFINITION(c.default_object_id),cc.definition,CAST(ISNULL(cc.is_persisted,0) AS bit),
	CONVERT(varchar(40),ic.seed_value),CONVERT(varchar(40),ic.increment_value),
	ISNULL((SELECT k.key_ordinal FROM sys.indexes AS i JOIN sys.index_columns AS k ON k.object_id=i.object_id AND k.index_id=i.index_id
	 WHERE i.object_id=c.object_id AND i.is_primary_key=1 AND k.column_id=c.column_id AND k.key_ordinal>0),0),
	c.generated_always_type,CAST(CASE WHEN c.is_hidden=1 THEN 1 ELSE 0 END AS bit),c.encryption_type,CAST(c.is_masked AS bit),
	CAST(c.is_ansi_padded AS bit),CAST(c.is_filestream AS bit),c.xml_collection_id,CAST(c.is_column_set AS bit),ISNULL(c.graph_type,0)
	FROM sys.columns AS c JOIN sys.types AS t ON t.user_type_id=c.user_type_id
	LEFT JOIN sys.computed_columns AS cc ON cc.object_id=c.object_id AND cc.column_id=c.column_id
	LEFT JOIN sys.identity_columns AS ic ON ic.object_id=c.object_id AND ic.column_id=c.column_id
	WHERE c.object_id IN ({RELATIONS}) ORDER BY c.object_id,c.column_id"
    )
}

/// A foreign key's name, or for a name SQL Server made up its columns and target: `([a],[b]) [schema].[table]([x],[y])`,
/// without the schema when the target is in the table's own. Needs `f` and its target `r`.
const FOREIGN_KEY_NAME: &str = "CASE WHEN f.is_system_named=1 THEN N'('+(SELECT STRING_AGG(QUOTENAME(COL_NAME(x.parent_object_id,x.parent_column_id))
	 COLLATE DATABASE_DEFAULT,N',') WITHIN GROUP (ORDER BY x.constraint_column_id) FROM sys.foreign_key_columns AS x WHERE x.constraint_object_id=f.object_id)
	 +N') '+CASE WHEN r.schema_id=f.schema_id THEN N'' ELSE QUOTENAME(SCHEMA_NAME(r.schema_id)) COLLATE DATABASE_DEFAULT+N'.' END
	 +QUOTENAME(r.name) COLLATE DATABASE_DEFAULT+N'('
	 +(SELECT STRING_AGG(QUOTENAME(COL_NAME(x.referenced_object_id,x.referenced_column_id)) COLLATE DATABASE_DEFAULT,N',')
	 WITHIN GROUP (ORDER BY x.constraint_column_id) FROM sys.foreign_key_columns AS x WHERE x.constraint_object_id=f.object_id)+N')'
	ELSE f.name COLLATE DATABASE_DEFAULT END";

fn foreign_keys_sql() -> String {
    format!(
        "SELECT f.parent_object_id,f.object_id,{FOREIGN_KEY_NAME},SCHEMA_NAME(r.schema_id),r.name,f.update_referential_action,f.delete_referential_action,
	CAST(f.is_disabled AS bit),CAST(f.is_not_trusted AS bit),CAST(f.is_not_for_replication AS bit),fc.constraint_column_id,
	COL_NAME(fc.parent_object_id,fc.parent_column_id),COL_NAME(fc.referenced_object_id,fc.referenced_column_id)
	FROM sys.foreign_keys AS f JOIN sys.objects AS r ON r.object_id=f.referenced_object_id
	JOIN sys.foreign_key_columns AS fc ON fc.constraint_object_id=f.object_id
	WHERE f.parent_object_id IN ({RELATIONS}) ORDER BY f.parent_object_id,CONVERT(varbinary(max),{FOREIGN_KEY_NAME}),fc.constraint_column_id"
    )
}

/// The tables where adding a column reaches no further than the table: not temporal, memory-optimized, ledger,
/// replicated, published, CDC-tracked, graph, file or external tables.
fn appendable_sql() -> String {
    format!(
        "SELECT t.object_id,CAST(CASE WHEN t.temporal_type=0 AND t.is_memory_optimized=0 AND t.ledger_type=0 AND t.is_tracked_by_cdc=0
	 AND t.is_replicated=0 AND t.is_merge_published=0 AND t.is_sync_tran_subscribed=0 AND t.has_replication_filter=0 AND t.is_node=0
	 AND t.is_edge=0 AND t.is_filetable=0 AND t.is_external=0 THEN 1 ELSE 0 END AS bit)
	FROM sys.tables AS t WHERE t.object_id IN ({RELATIONS})"
    )
}

/// What a column's declaration holds beyond its snapshot entry.
#[derive(Debug, Clone, Default)]
struct Physical {
    user_defined: bool,
    ansi_padded: bool,
    filestream: bool,
    xml_collection: i64,
    column_set: bool,
    graph: i64,
    plain: bool,
}

/// The tag a column is added with: a nullable built-in column without a default, identity, computation or any other
/// option; "" when it cannot be added.
fn append_type(column: &Column, physical: &Physical) -> String {
    if !column.nullable || column.primary_key != 0 || column.default.is_some() || !physical.plain || physical.user_defined {
        return String::new();
    }
    if physical.filestream || physical.xml_collection != 0 || physical.column_set || physical.graph != 0 {
        return String::new();
    }
    let family = column.data_type.split('(').next().unwrap_or_default();
    if crate::sqlserver_migration::column_type(family, &column.data_type).is_none() {
        return String::new();
    }
    // A character or binary column added under ANSI_PADDING OFF would differ from one declared under ON.
    if crate::sqlserver_migration::padded(family) && !physical.ansi_padded {
        return String::new();
    }
    format!("sqlserver_{family}")
}

/// The append proof of a table: its whole facet map as the structure, and each column's full declaration.
fn append_proof(table: &Table, physical: &[Physical]) -> Result<AppendProof, Failure> {
    let structure = digest(&json!(["dataflect-sqlserver-append-v1", table.facets]))?;
    let mut columns = Vec::with_capacity(table.columns.len());
    for (column, physical) in table.columns.iter().zip(physical) {
        let declaration = digest(&json!([
            column.name,
            column.data_type,
            column.nullable,
            column.default,
            column.options,
            physical.user_defined,
            physical.ansi_padded,
            physical.filestream,
            physical.xml_collection,
            physical.column_set,
            physical.graph,
        ]))?;
        columns.push(AppendColumn {
            name: column.name.clone(),
            declaration,
            add_type: append_type(column, physical),
            add_default: String::new(),
            add_default_constraint: String::new(),
        });
    }
    Ok(AppendProof { structure, columns })
}

/// Every definition that is not a column or a foreign key, one row per facet part: the table, the facet name and its
/// parts in order. A NULL part is a definition the login may not see.
///
/// SQL Server names a constraint declared without a name at random, so two identical tables would differ by those
/// names: such a constraint is named by what it is instead. A primary key is `primary key`, a unique constraint
/// `unique` and its columns, a default `default` and its column, a check `check`, its column and the SHA-256 of its
/// definition.
fn facets_sql() -> String {
    format!(
        "SELECT o.object_id,N'object definition',0,CASE WHEN o.type='V' THEN OBJECT_DEFINITION(o.object_id) COLLATE DATABASE_DEFAULT ELSE
	(SELECT CONCAT(t.lock_escalation_desc COLLATE DATABASE_DEFAULT,N'|',t.is_memory_optimized,N'|',t.durability_desc COLLATE DATABASE_DEFAULT,N'|',t.temporal_type,N'|',t.ledger_type,
	 N'|',t.is_tracked_by_cdc,N'|',t.is_replicated,N'|',t.text_in_row_limit,N'|',t.large_value_types_out_of_row,N'|',d.type COLLATE DATABASE_DEFAULT,N'|',d.name COLLATE DATABASE_DEFAULT,
	 N'|',(SELECT STRING_AGG(CONCAT(p.partition_number,N':',p.data_compression_desc COLLATE DATABASE_DEFAULT),N',') WITHIN GROUP (ORDER BY p.partition_number)
	  FROM sys.partitions AS p WHERE p.object_id=t.object_id AND p.index_id IN (0,1)))
	 FROM sys.tables AS t JOIN sys.indexes AS hi ON hi.object_id=t.object_id AND hi.index_id IN (0,1)
	 JOIN sys.data_spaces AS d ON d.data_space_id=hi.data_space_id WHERE t.object_id=o.object_id) END
	FROM sys.objects AS o WHERE o.object_id IN ({RELATIONS})
	UNION ALL
	SELECT i.object_id,N'index '+CASE WHEN EXISTS(SELECT 1 FROM sys.key_constraints AS kc WHERE kc.parent_object_id=i.object_id
	 AND kc.unique_index_id=i.index_id AND kc.is_system_named=1) THEN CASE WHEN i.is_primary_key=1 THEN N'primary key' ELSE N'unique '
	 +(SELECT STRING_AGG(QUOTENAME(COL_NAME(k.object_id,k.column_id)) COLLATE DATABASE_DEFAULT,N',') WITHIN GROUP (ORDER BY k.key_ordinal)
	  FROM sys.index_columns AS k WHERE k.object_id=i.object_id AND k.index_id=i.index_id AND k.key_ordinal>0) END
	 ELSE i.name COLLATE DATABASE_DEFAULT END,0,CONCAT(i.type_desc COLLATE DATABASE_DEFAULT,N'|',i.is_unique,N'|',i.is_primary_key,N'|',i.is_unique_constraint,N'|',
	 i.is_disabled,N'|',i.ignore_dup_key,N'|',i.fill_factor,N'|',i.is_padded,N'|',i.allow_row_locks,N'|',i.allow_page_locks,N'|',
	 i.has_filter,N'|',i.filter_definition COLLATE DATABASE_DEFAULT,N'|',
	 (SELECT STRING_AGG(CONCAT(QUOTENAME(COL_NAME(k.object_id,k.column_id)) COLLATE DATABASE_DEFAULT,N' ',k.key_ordinal,N' ',k.is_descending_key,N' ',k.is_included_column,
	  N' ',k.partition_ordinal),N',') WITHIN GROUP (ORDER BY k.key_ordinal,k.index_column_id)
	  FROM sys.index_columns AS k WHERE k.object_id=i.object_id AND k.index_id=i.index_id))
	FROM sys.indexes AS i WHERE i.object_id IN ({RELATIONS}) AND i.index_id>0 AND i.is_hypothetical=0
	UNION ALL
	SELECT c.parent_object_id,N'constraint '+CASE WHEN c.is_system_named=1 THEN N'check '
	 +ISNULL(QUOTENAME(COL_NAME(c.parent_object_id,c.parent_column_id)) COLLATE DATABASE_DEFAULT+N' ',N'')
	 +CONVERT(nvarchar(64),HASHBYTES('SHA2_256',c.definition),2) ELSE c.name COLLATE DATABASE_DEFAULT END,0,CONCAT(c.is_disabled,N'|',c.is_not_trusted,N'|',c.is_not_for_replication,N'|',
	 COL_NAME(c.parent_object_id,c.parent_column_id) COLLATE DATABASE_DEFAULT,N'|')+c.definition COLLATE DATABASE_DEFAULT
	FROM sys.check_constraints AS c WHERE c.parent_object_id IN ({RELATIONS})
	UNION ALL
	SELECT d.parent_object_id,N'constraint '+CASE WHEN d.is_system_named=1 THEN N'default '
	 +QUOTENAME(COL_NAME(d.parent_object_id,d.parent_column_id)) COLLATE DATABASE_DEFAULT ELSE d.name COLLATE DATABASE_DEFAULT END,0,CONCAT(COL_NAME(d.parent_object_id,d.parent_column_id) COLLATE DATABASE_DEFAULT,N'|')+d.definition COLLATE DATABASE_DEFAULT
	FROM sys.default_constraints AS d WHERE d.parent_object_id IN ({RELATIONS})
	UNION ALL
	SELECT r.parent_id,N'trigger '+r.name,0,CONCAT(r.is_disabled,N'|',r.is_instead_of_trigger,N'|',r.is_not_for_replication,N'|')+OBJECT_DEFINITION(r.object_id) COLLATE DATABASE_DEFAULT
	FROM sys.triggers AS r WHERE r.parent_id IN ({RELATIONS})
	UNION ALL
	SELECT f.parent_object_id,N'foreign key '+{FOREIGN_KEY_NAME},0,CONCAT(f.is_disabled,N'|',f.is_not_trusted,N'|',f.is_not_for_replication)
	FROM sys.foreign_keys AS f JOIN sys.objects AS r ON r.object_id=f.referenced_object_id WHERE f.parent_object_id IN ({RELATIONS})"
    )
}

/// The catalog spelling of a column's type: a system type with its size, or `schema.name` for an alias type.
pub(crate) fn type_text(name: &str, user_defined: bool, type_schema: &str, system: &str, length: i64, precision: i64, scale: i64) -> String {
    if user_defined {
        return format!("{type_schema}.{name}");
    }
    let name = system.to_lowercase();
    match name.as_str() {
        "varchar" | "char" | "varbinary" | "binary" => {
            if length == -1 {
                format!("{name}(max)")
            } else {
                format!("{name}({length})")
            }
        }
        "nvarchar" | "nchar" => {
            if length == -1 {
                format!("{name}(max)")
            } else {
                format!("{name}({})", length / 2)
            }
        }
        "decimal" | "numeric" => format!("{name}({precision},{scale})"),
        "datetime2" | "time" | "datetimeoffset" => format!("{name}({scale})"),
        _ => name,
    }
}

/// One object as the list reads it.
#[derive(Debug, Clone, PartialEq)]
struct Listed {
    id: i64,
    name: String,
    view: bool,
    modified: String,
    readable: bool,
}

async fn list(conn: &mut tds::Conn, schema: &str) -> Result<Vec<Listed>, Failure> {
    let (found, more) = rows(conn, &objects_sql(), &[("schema", Param::Text(schema))], usize::MAX).await?;
    if more || found.len() > crate::browse::OBJECT_LIMIT {
        return Err(failed());
    }
    let mut listed = Vec::with_capacity(found.len());
    for row in found {
        let [id, name, kind, modified, readable] = row.as_slice() else { return Err(failed()) };
        let name = text(name)?;
        if !valid_identifier(&name) {
            return Err(failed());
        }
        listed.push(Listed { id: int(id)?, name, view: text(kind)?.trim() == "V", modified: text(modified)?, readable: flag(readable)? });
    }
    Ok(listed)
}

async fn read(conn: &mut tds::Conn, schema: &str) -> Result<(Snapshot, bool), Failure> {
    let arguments = [("schema", Param::Text(schema))];
    let before = list(conn, schema).await?;
    if before.len() >= crate::browse::OBJECT_LIMIT {
        return Err(failed());
    }
    let (permitted, _) = rows(conn, "SELECT CAST(CASE WHEN HAS_PERMS_BY_NAME(NULL,'DATABASE','VIEW DEFINITION')=1 THEN 1 ELSE 0 END AS bit)", &[], 1).await?;
    let definitions_visible = flag(permitted.first().and_then(|row| row.first()).ok_or_else(failed)?)?;
    let mut tables: Vec<Table> = Vec::with_capacity(before.len());
    let mut index: HashMap<i64, usize> = HashMap::new();
    for listed in &before {
        index.insert(listed.id, tables.len());
        tables.push(Table {
            object: Object { schema: schema.to_owned(), name: listed.name.clone(), kind: if listed.view { "view" } else { "table" }.into() },
            columns: Vec::new(),
            facets: BTreeMap::new(),
            foreign_keys: Vec::new(),
            migration_append: None,
            migration_indexes: None,
            limitations: Vec::new(),
        });
    }
    let limit = |table: &mut Table, limitation: &str| {
        if !table.limitations.iter().any(|known| known == limitation) {
            table.limitations.push(limitation.to_owned());
        }
    };

    let mut physical: Vec<Vec<Physical>> = vec![Vec::new(); tables.len()];
    let (found, _) = rows(conn, &columns_sql(), &arguments, usize::MAX).await?;
    for row in found {
        let [
            object,
            _,
            name,
            type_name,
            user_defined,
            type_schema,
            system,
            length,
            precision,
            scale,
            nullable,
            identity,
            computed,
            sparse,
            rowguid,
            collation,
            default,
            expression,
            persisted,
            seed,
            increment,
            key,
            generated,
            hidden,
            encryption,
            masked,
            ansi_padded,
            filestream,
            xml_collection,
            column_set,
            graph,
        ] = row.as_slice()
        else {
            return Err(failed());
        };
        let Some(&at) = index.get(&int(object)?) else { continue };
        let table = &mut tables[at];
        let name = text(name)?;
        let data_type = type_text(
            &text(type_name)?,
            flag(user_defined)?,
            &nullable_text(type_schema)?.unwrap_or_default(),
            &text(system)?,
            int(length)?,
            int(precision)?,
            int(scale)?,
        );
        let mut extra = Vec::new();
        if flag(identity)? {
            extra.push(format!("IDENTITY({},{})", nullable_text(seed)?.unwrap_or_default(), nullable_text(increment)?.unwrap_or_default()));
        }
        for (on, word) in
            [(flag(rowguid)?, "ROWGUIDCOL"), (flag(sparse)?, "SPARSE"), (flag(persisted)?, "PERSISTED"), (flag(hidden)?, "HIDDEN"), (flag(masked)?, "MASKED")]
        {
            if on {
                extra.push(word.to_owned());
            }
        }
        match int(generated)? {
            0 => {}
            kind => extra.push(format!("GENERATED ALWAYS {kind}")),
        }
        if !matches!(encryption, Value::Null) {
            extra.push(format!("ENCRYPTED {}", int(encryption)?));
        }
        let expression = nullable_text(expression)?;
        if flag(computed)? && expression.is_none() {
            limit(table, "definitions");
        }
        physical[at].push(Physical {
            user_defined: flag(user_defined)?,
            ansi_padded: flag(ansi_padded)?,
            filestream: flag(filestream)?,
            xml_collection: int(xml_collection)?,
            column_set: flag(column_set)?,
            graph: int(graph)?,
            plain: extra.is_empty() && !flag(computed)?,
        });
        let options = json!([extra.join(" "), expression.unwrap_or_default(), nullable_text(collation)?.unwrap_or_default()]);
        table.columns.push(Column {
            name,
            data_type,
            nullable: flag(nullable)?,
            default: nullable_text(default)?,
            primary_key: int(key)?,
            options: crate::json::go_encode(&options).map_err(|_| failed())?,
        });
    }

    let (found, _) = rows(conn, &foreign_keys_sql(), &arguments, usize::MAX).await?;
    let mut current: Option<(usize, i64)> = None;
    for row in found {
        let [parent, id, name, target_schema, target_name, update, delete, _, _, _, _, from, to] = row.as_slice() else { return Err(failed()) };
        let Some(&at) = index.get(&int(parent)?) else { continue };
        let id = int(id)?;
        let (from, to) = (nullable_text(from)?, nullable_text(to)?);
        let table = &mut tables[at];
        if current != Some((at, id)) {
            current = Some((at, id));
            let (update, delete) = (relationship_action(int(update)?), relationship_action(int(delete)?));
            if update.is_empty() || delete.is_empty() {
                return Err(failed());
            }
            table.foreign_keys.push(ForeignKey {
                name: text(name)?,
                target_schema: text(target_schema)?,
                target_name: text(target_name)?,
                columns: Vec::new(),
                on_update: update.into(),
                on_delete: delete.into(),
                match_type: "NONE".into(),
            });
        }
        let (Some(from), Some(to)) = (from, to) else {
            limit(table, "foreign_keys");
            continue;
        };
        table.foreign_keys.last_mut().ok_or_else(failed)?.columns.push(ColumnPair { from, to: Some(to) });
    }

    let (found, _) = rows(conn, &facets_sql(), &arguments, usize::MAX).await?;
    let mut parts: BTreeMap<(usize, String), Option<String>> = BTreeMap::new();
    for row in found {
        let [object, name, _, definition] = row.as_slice() else { return Err(failed()) };
        let Some(&at) = index.get(&int(object)?) else { continue };
        let name = text(name)?;
        if parts.insert((at, name), nullable_text(definition)?).is_some() {
            return Err(failed());
        }
    }
    for ((at, name), definition) in parts {
        let table = &mut tables[at];
        match definition {
            Some(definition) => {
                table.facets.insert(name, digest(&json!(definition))?);
            }
            None => {
                let limitation = if name.starts_with("trigger ") { "triggers" } else { "definitions" };
                limit(table, limitation);
                table.facets.insert(name, String::new());
            }
        }
    }
    for table in &mut tables {
        table.limitations.sort();
    }

    let (found, _) = rows(conn, &appendable_sql(), &arguments, usize::MAX).await?;
    for row in found {
        let [object, appendable] = row.as_slice() else { return Err(failed()) };
        let Some(&at) = index.get(&int(object)?) else { continue };
        let table = &tables[at];
        if flag(appendable)? && table.object.kind == "table" && table.limitations.is_empty() && physical[at].len() == table.columns.len() {
            let proof = append_proof(table, &physical[at])?;
            tables[at].migration_append = Some(proof);
        }
    }

    // Nothing may have changed while the parts were read.
    if list(conn, schema).await? != before {
        return Err(failed());
    }
    let complete = definitions_visible && before.iter().all(|listed| listed.readable);
    let snapshot = Snapshot {
        engine: "sqlserver",
        tables,
        schema_name: String::new(),
        namespaces: Vec::new(),
        scope_complete: None,
        relationships_limited: false,
        migration_relation_names: None,
    };
    Ok((snapshot, complete))
}

/// SQL Server 2022 (16.x) or later, whose catalog has every column the snapshot reads.
pub(crate) fn supported(version: &str) -> bool {
    version.split_once('.').and_then(|(major, _)| major.parse::<i64>().ok()).is_some_and(|major| major >= 16)
}

/// The snapshot of `schema` on an open session, for a migration: the schema is named, not listed, and a schema the
/// session cannot see is empty.
pub(crate) async fn snapshot_on(conn: &mut tds::Conn, schema: &str) -> Result<Snapshot, SnapshotError> {
    let (snapshot, complete) = read(conn, schema).await.map_err(|failure| SnapshotError::Issue(failure.issue()))?;
    crate::schema::finish(snapshot, schema, vec![schema.to_owned()], complete).map_err(SnapshotError::Schema)
}

/// Why a snapshot was not taken: a connection or catalog issue, or a schema the snapshot cannot describe.
pub(crate) enum SnapshotError {
    Issue(Issue),
    Schema(crate::schema::SchemaError),
}

/// The snapshot of `schema`, which must be one of the schemas the login can read.
pub(crate) async fn schema_snapshot(source: &Source, schema: &str) -> Result<Snapshot, SnapshotError> {
    let unavailable = || SnapshotError::Schema(crate::schema::SchemaError::new("Choose an exact, available namespace for the native schema snapshot."));
    if !valid_identifier(schema) {
        return Err(unavailable());
    }
    let namespaces = crate::sqlserver::schema_names(source).await.map_err(SnapshotError::Issue)?;
    if !namespaces.iter().any(|name| name == schema) {
        return Err(unavailable());
    }
    let read = crate::sqlserver::with_session(source, "native-schema-snapshot", async |session, _| {
        if !supported(&session.version) {
            return Ok(None);
        }
        read(&mut session.conn, schema).await.map(Some)
    })
    .await
    .map_err(SnapshotError::Issue)?;
    let Some((snapshot, complete)) = read else {
        return Err(SnapshotError::Schema(crate::schema::SchemaError::new("Schema snapshots need SQL Server 2022 or later.")));
    };
    crate::schema::finish(snapshot, schema, namespaces, complete).map_err(SnapshotError::Schema)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spells_types_as_the_catalog_declares_them() {
        assert_eq!(type_text("nvarchar", false, "sys", "nvarchar", 80, 0, 0), "nvarchar(40)");
        assert_eq!(type_text("varchar", false, "sys", "varchar", -1, 0, 0), "varchar(max)");
        assert_eq!(type_text("decimal", false, "sys", "decimal", 9, 9, 2), "decimal(9,2)");
        assert_eq!(type_text("datetime2", false, "sys", "datetime2", 8, 27, 7), "datetime2(7)");
        assert_eq!(type_text("INT", false, "sys", "INT", 4, 10, 0), "int");
        assert_eq!(type_text("money_code", true, "dbo", "nvarchar", 24, 0, 0), "dbo.money_code");
    }
}
