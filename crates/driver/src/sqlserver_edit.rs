//! `native-sqlserver-row-review` and `native-sqlserver-row-apply` (`sqlserver_write.go`,
//! `sqlserver_write_scope.go`): a reviewed change of up to eight integer, `nvarchar` or decimal cells of one row,
//! found by an integer primary key and witnessed by its `rowversion`.
//!
//! Only an exact rule of a classifying machine policy grants the write ([`crate::policy::sqlserver_row_write`]).
//! The review proves the table, the columns and the privileges, reads the row and digests what it proved with the
//! statement. The apply locks the table in a serializable transaction, proves and digests it all again, and updates
//! the row only when the digest is the reviewed one, the policy still grants it and the update's output is the
//! reviewed change.

use std::collections::HashMap;

use serde::Serialize;
use serde_json::Value as Json;
use sha2::{Digest, Sha256};

use crate::browse::Object;
use crate::issue::Issue;
use crate::source::Source;
use crate::sqlserver::{Failure, quote, valid_identifier};
use crate::tds::{self, Conn, Param, Token, Value};

pub(crate) const REVIEW: &str = "native-sqlserver-row-review";
pub(crate) const APPLY: &str = "native-sqlserver-row-apply";
/// The largest request (`sqlServerEditBatchRequestLimit`), and the largest one without `changes`.
pub(crate) const REQUEST_LIMIT: usize = 512 * 1024;
const SINGLE_REQUEST_LIMIT: usize = 64 * 1024;
const TEXT_LIMIT: usize = 4096;
const BATCH_MAX: usize = 8;
const BUDGET: std::time::Duration = std::time::Duration::from_secs(30);

// ---------------------------------------------------------------------------------------------------------------
// The request (`decodeSQLServerEditRequest`).

/// A nullable before and after value (`sqlServerEditNullableValues`).
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
struct Nullable {
    before: Option<String>,
    after: Option<String>,
}

/// One cell's change (`sqlServerEditChange`), in Go's field order for the digest.
#[derive(Debug, Clone, Default, Serialize)]
struct Change {
    column: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    before: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    after: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    text_values: Option<Nullable>,
    #[serde(skip_serializing_if = "Option::is_none")]
    decimal_values: Option<Nullable>,
}

/// `sqlServerEditRequest`, in Go's field order for the digest.
#[derive(Debug, Clone, Default, Serialize)]
struct Edit {
    environment: String,
    key_column: String,
    column: String,
    rowversion_column: String,
    key: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    before: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    after: String,
    rowversion: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    digest: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    text_values: Option<Nullable>,
    #[serde(skip_serializing_if = "Option::is_none")]
    decimal_values: Option<Nullable>,
    #[serde(skip_serializing_if = "Option::is_none")]
    changes: Option<Vec<Change>>,
}

impl Edit {
    /// `cellChanges`: a batch's changes, or the single change.
    fn cell_changes(&self) -> Vec<Change> {
        match &self.changes {
            Some(changes) => changes.clone(),
            None => vec![Change {
                column: self.column.clone(),
                before: self.before.clone(),
                after: self.after.clone(),
                text_values: self.text_values.clone(),
                decimal_values: self.decimal_values.clone(),
            }],
        }
    }

    /// `valueArgumentName`.
    fn value_argument(&self, index: usize) -> String {
        if self.changes.is_some() { format!("value{index}") } else { "value".to_owned() }
    }
}

/// A decoded request.
struct Request {
    operation: String,
    source: Source,
    object: Object,
    edit: Option<Edit>,
}

/// Every key once, at any depth; nulls are allowed here, where Go reads each value by its own type.
fn unique_keys(input: &[u8]) -> bool {
    use serde::de::{self, Deserializer, MapAccess, SeqAccess, Visitor};
    struct Unique;
    impl<'de> Visitor<'de> for Unique {
        type Value = ();
        fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
            formatter.write_str("JSON")
        }
        fn visit_bool<E>(self, _: bool) -> Result<(), E> {
            Ok(())
        }
        fn visit_i64<E>(self, _: i64) -> Result<(), E> {
            Ok(())
        }
        fn visit_u64<E>(self, _: u64) -> Result<(), E> {
            Ok(())
        }
        fn visit_f64<E>(self, _: f64) -> Result<(), E> {
            Ok(())
        }
        fn visit_str<E>(self, _: &str) -> Result<(), E> {
            Ok(())
        }
        fn visit_unit<E>(self) -> Result<(), E> {
            Ok(())
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
            while seq.next_element_seed(Seed)?.is_some() {}
            Ok(())
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
            let mut seen = std::collections::HashSet::new();
            while let Some(key) = map.next_key::<String>()? {
                if !seen.insert(key) {
                    return Err(de::Error::custom("repeated key"));
                }
                map.next_value_seed(Seed)?;
            }
            Ok(())
        }
    }
    struct Seed;
    impl<'de> de::DeserializeSeed<'de> for Seed {
        type Value = ();
        fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
            deserializer.deserialize_any(Unique)
        }
    }
    let mut deserializer = serde_json::Deserializer::from_slice(input);
    deserializer.deserialize_any(Unique).is_ok() && deserializer.end().is_ok()
}

/// A string of a strict object: never null (`decodeRestoreValue`).
fn string(value: &Json) -> Option<String> {
    value.as_str().map(str::to_owned)
}

/// `decodeSQLServerEditString`: a string other than empty.
fn nonempty(value: &Json) -> Option<String> {
    string(value).filter(|text| !text.is_empty())
}

/// `decodeSQLServerEditSource`: `read_only` given, then `decodeRestoreSource`.
fn decode_source(value: &Json) -> Option<Source> {
    let Json::Object(fields) = value else { return None };
    if !fields.contains_key("read_only") {
        return None;
    }
    for (key, value) in fields {
        let valid = match key.as_str() {
            "engine"
            | "path"
            | "host"
            | "database"
            | "user"
            | "password"
            | "ca_certificate_pem"
            | "client_certificate_pem"
            | "client_private_key_pem"
            | "ssh_bastion" => value.is_string(),
            "port" => value.as_u64().is_some_and(|port| port <= u64::from(u16::MAX)),
            "local_plaintext" | "read_only" => value.is_boolean(),
            // A time zone is only for MySQL, which is no SQL Server source.
            _ => false,
        };
        if !valid {
            return None;
        }
    }
    serde_json::from_value(value.clone()).ok()
}

/// `decodeSQLServerEditFields` of the object.
fn decode_object(value: &Json) -> Option<Object> {
    let Json::Object(fields) = value else { return None };
    let mut object = Object { schema: String::new(), name: String::new(), kind: String::new() };
    for (key, value) in fields {
        let field = match key.as_str() {
            "schema" => &mut object.schema,
            "name" => &mut object.name,
            "kind" => &mut object.kind,
            _ => return None,
        };
        *field = nonempty(value)?;
    }
    Some(object)
}

/// `decodeSQLServerEditNullable`: exactly `before` and `after`, each null or a string.
fn decode_nullable(value: &Json) -> Option<Nullable> {
    let Json::Object(fields) = value else { return None };
    let read = |value: &Json| match value {
        Json::Null => Some(None),
        Json::String(text) => Some(Some(text.clone())),
        _ => None,
    };
    if fields.len() != 2 {
        return None;
    }
    Some(Nullable { before: read(fields.get("before")?)?, after: read(fields.get("after")?)? })
}

/// One change of a batch.
fn decode_change(value: &Json) -> Option<Change> {
    let Json::Object(fields) = value else { return None };
    let mut change = Change::default();
    for (key, value) in fields {
        match key.as_str() {
            "column" => change.column = nonempty(value)?,
            "before" => change.before = nonempty(value)?,
            "after" => change.after = nonempty(value)?,
            "text_values" => change.text_values = Some(decode_nullable(value)?),
            "decimal_values" => change.decimal_values = Some(decode_nullable(value)?),
            _ => return None,
        }
    }
    Some(change)
}

/// `native_sqlserver_edit`.
fn decode_edit(value: &Json) -> Option<Edit> {
    let Json::Object(fields) = value else { return None };
    let mut edit = Edit::default();
    for (key, value) in fields {
        let field = match key.as_str() {
            "changes" => {
                let Json::Array(items) = value else { return None };
                if items.len() > BATCH_MAX || items.len() < 2 {
                    return None;
                }
                edit.changes = Some(items.iter().map(decode_change).collect::<Option<_>>()?);
                continue;
            }
            "text_values" => {
                edit.text_values = Some(decode_nullable(value)?);
                continue;
            }
            "decimal_values" => {
                edit.decimal_values = Some(decode_nullable(value)?);
                continue;
            }
            "environment" => &mut edit.environment,
            "key_column" => &mut edit.key_column,
            "column" => &mut edit.column,
            "rowversion_column" => &mut edit.rowversion_column,
            "key" => &mut edit.key,
            "before" => &mut edit.before,
            "after" => &mut edit.after,
            "rowversion" => &mut edit.rowversion,
            "digest" => &mut edit.digest,
            _ => return None,
        };
        *field = nonempty(value)?;
    }
    Some(edit)
}

/// `decodeSQLServerEditRequest`: a strict request of at most 512 KiB, or 64 KiB without `changes`.
fn decode(input: &[u8]) -> Option<Request> {
    if input.len() > REQUEST_LIMIT || std::str::from_utf8(input).is_err() || !crate::import_values::valid_surrogates(input) || !unique_keys(input) {
        return None;
    }
    let Json::Object(fields) = serde_json::from_slice::<Json>(input).ok()? else { return None };
    let mut request = Request {
        operation: String::new(),
        source: serde_json::from_value(serde_json::json!({"engine": ""})).ok()?,
        object: Object { schema: String::new(), name: String::new(), kind: String::new() },
        edit: None,
    };
    for (key, value) in &fields {
        match key.as_str() {
            "operation" => request.operation = string(value)?,
            "source" => request.source = decode_source(value)?,
            "object" => request.object = decode_object(value)?,
            "native_sqlserver_edit" => request.edit = Some(decode_edit(value)?),
            _ => return None,
        }
    }
    if input.len() > SINGLE_REQUEST_LIMIT && request.edit.as_ref().is_none_or(|edit| edit.changes.is_none()) {
        return None;
    }
    Some(request)
}

// ---------------------------------------------------------------------------------------------------------------
// Validation (`validSQLServerEdit`).

/// One cell's typed values (`sqlServerEditCellValues`).
#[derive(Debug, Clone)]
struct Cell {
    before: i64,
    after: i64,
    text: Option<Nullable>,
    decimal: Option<Nullable>,
}

impl Cell {
    /// `nullableValues`.
    fn nullable(&self) -> Option<&Nullable> {
        self.text.as_ref().or(self.decimal.as_ref())
    }
}

/// The request's typed values (`sqlServerEditValues`).
#[derive(Debug)]
struct Values {
    key: i64,
    row_version: Vec<u8>,
    cells: Vec<Cell>,
}

/// `parseSQLServerEditInteger`: a canonical 64-bit integer.
fn integer(value: &str) -> Option<i64> {
    value.parse::<i64>().ok().filter(|parsed| parsed.to_string() == value)
}

/// `validSQLServerEditText`.
fn valid_text(value: Option<&str>) -> bool {
    value.is_none_or(|text| text.len() <= TEXT_LIMIT && !text.contains('\0'))
}

/// `validSQLServerEditDecimal`.
fn valid_decimal(value: Option<&str>) -> bool {
    value.is_none_or(|text| crate::sqlserver_select::decimal_shape(text).is_some())
}

/// `validSQLServerEditCell`.
fn valid_cell(change: &Change) -> Option<Cell> {
    let mut cell = Cell { before: 0, after: 0, text: change.text_values.clone(), decimal: change.decimal_values.clone() };
    if let Some(nullable) = cell.nullable() {
        let (before, after) = (nullable.before.as_deref(), nullable.after.as_deref());
        if !change.before.is_empty()
            || !change.after.is_empty()
            || cell.text.is_some() && cell.decimal.is_some()
            || before.is_none() && after.is_none()
            || before.is_some() && before == after
        {
            return None;
        }
        let valid = if cell.decimal.is_some() { valid_decimal } else { valid_text };
        if !valid(before) || !valid(after) {
            return None;
        }
    } else {
        let (before, after) = (integer(&change.before)?, integer(&change.after)?);
        if before == after {
            return None;
        }
        (cell.before, cell.after) = (before, after);
    }
    Some(cell)
}

fn validate(request: &Request) -> Option<Values> {
    let edit = request.edit.as_ref()?;
    let apply = request.operation == APPLY;
    let object = &request.object;
    if !crate::sqlserver::valid_direct_source(&request.source)
        || request.source.read_only == apply
        || object.kind != "table"
        || !valid_identifier(&object.schema)
        || !valid_identifier(&object.name)
        || edit.environment != "development" && edit.environment != "staging"
        || apply && !crate::migration::valid_digest(&edit.digest)
        || !apply && !edit.digest.is_empty()
        || !valid_identifier(&edit.key_column)
        || !valid_identifier(&edit.rowversion_column)
        || edit.key_column == edit.rowversion_column
    {
        return None;
    }
    let key = integer(&edit.key)?;
    let changes = edit.cell_changes();
    let batch = edit.changes.is_some();
    if batch
        && (changes.len() < 2
            || changes.len() > BATCH_MAX
            || !edit.column.is_empty()
            || !edit.before.is_empty()
            || !edit.after.is_empty()
            || edit.text_values.is_some()
            || edit.decimal_values.is_some()
            || crate::sqlserver_select::equal_fold(&edit.key_column, &edit.rowversion_column))
    {
        return None;
    }
    let mut cells = Vec::with_capacity(changes.len());
    for (index, change) in changes.iter().enumerate() {
        let equal_name = |name: &str| name == change.column || batch && crate::sqlserver_select::equal_fold(name, &change.column);
        if !valid_identifier(&change.column)
            || equal_name(&edit.key_column)
            || equal_name(&edit.rowversion_column)
            || changes[..index].iter().any(|previous| equal_name(&previous.column))
        {
            return None;
        }
        cells.push(valid_cell(change)?);
    }
    let row_version = hex_decode(&edit.rowversion).filter(|bytes| bytes.len() == 8)?;
    Some(Values { key, row_version, cells })
}

/// Lowercase hexadecimal, as `hex.EncodeToString` writes it.
fn hex_decode(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) || !text.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)) {
        return None;
    }
    (0..text.len()).step_by(2).map(|index| u8::from_str_radix(&text[index..index + 2], 16).ok()).collect()
}

// ---------------------------------------------------------------------------------------------------------------
// Statements.

/// `sqlServerEditWitness`: text as its exact UTF-16 bytes, a decimal as its text.
fn witness(change: &Change, column: &str) -> String {
    if change.text_values.is_some() {
        format!("CONVERT(varbinary(8000),{column})")
    } else if change.decimal_values.is_some() {
        format!("CONVERT(varchar(82),{column})")
    } else {
        column.to_owned()
    }
}

/// `sqlServerEditReadSQL`.
fn read_sql(object: &Object, edit: &Edit, lock: bool) -> String {
    let mut table = format!("{}.{}", quote(&object.schema), quote(&object.name));
    if lock {
        table.push_str(" WITH (TABLOCKX,HOLDLOCK)");
    }
    let mut projection = vec![quote(&edit.key_column)];
    projection.extend(edit.cell_changes().iter().map(|change| witness(change, &quote(&change.column))));
    projection.push(quote(&edit.rowversion_column));
    format!(
        "SELECT {} FROM {table} WHERE {}=@key AND OBJECT_ID(@relation,N'U')=@object_id OPTION (EXPAND VIEWS)",
        projection.join(","),
        quote(&edit.key_column)
    )
}

/// `sqlServerEditUpdateSQL`.
fn update_sql(object: &Object, edit: &Edit) -> String {
    let target = format!("{}.{}", quote(&object.schema), quote(&object.name));
    let (key, version) = (quote(&edit.key_column), quote(&edit.rowversion_column));
    let mut assignments = Vec::new();
    let mut projection = vec![format!("INSERTED.{key}")];
    for (index, change) in edit.cell_changes().iter().enumerate() {
        let column = quote(&change.column);
        assignments.push(format!("{column}=@{}", edit.value_argument(index)));
        projection.push(witness(change, &format!("INSERTED.{column}")));
    }
    projection.push(format!("INSERTED.{version}"));
    format!("UPDATE {target} SET {} OUTPUT {} WHERE {key}=@key AND {version}=@rowversion", assignments.join(","), projection.join(","))
}

pub(crate) const PERMISSION_PROOF: &str = "SELECT CONVERT(bit,CASE WHEN
	HAS_PERMS_BY_NAME(NULL,'DATABASE','VIEW DEFINITION')=1
	AND HAS_PERMS_BY_NAME(N'sys.sql_expression_dependencies','OBJECT','SELECT')=1
	AND NOT EXISTS (SELECT 1 FROM sys.database_permissions AS p
		JOIN sys.user_token AS u ON u.principal_id=p.grantee_principal_id
		WHERE p.state='D' AND p.permission_name IN ('VIEW DEFINITION','VIEW SECURITY DEFINITION','CONTROL'))
	THEN 1 ELSE 0 END)";

pub(crate) fn table_proof() -> String {
    format!(
        "SELECT o.object_id,CONVERT(varchar(33),o.create_date,126),CONVERT(varchar(33),o.modify_date,126),
	(SELECT COUNT(*) FROM sys.indexes AS i JOIN sys.index_columns AS k ON k.object_id=i.object_id AND k.index_id=i.index_id
	 WHERE i.object_id=o.object_id AND i.is_primary_key=1 AND i.is_disabled=0 AND i.is_hypothetical=0 AND k.key_ordinal>0)
	FROM sys.tables AS o JOIN sys.schemas AS s ON s.schema_id=o.schema_id{}{}
	AND DB_ID()>4 AND o.is_external=0 AND o.is_filetable=0 AND o.is_memory_optimized=0 AND o.temporal_type=0
	AND o.ledger_type=0 AND o.is_node=0 AND o.is_edge=0 AND o.is_remote_data_archive_enabled=0
	AND o.is_replicated=0 AND o.is_merge_published=0 AND o.is_sync_tran_subscribed=0 AND o.is_tracked_by_cdc=0
	AND EXISTS (SELECT 1 FROM sys.databases AS d WHERE d.database_id=DB_ID() AND d.is_read_only=0 AND d.delayed_durability<>2)
	AND NOT EXISTS (SELECT 1 FROM sys.computed_columns AS cc WHERE cc.object_id=o.object_id)
	AND NOT EXISTS (SELECT 1 FROM sys.check_constraints AS ck WHERE ck.parent_object_id=o.object_id)
	AND NOT EXISTS (SELECT 1 FROM sys.triggers AS tr WHERE tr.parent_id=o.object_id AND tr.is_disabled=0)
	AND NOT EXISTS (SELECT 1 FROM sys.foreign_keys AS fk WHERE fk.parent_object_id=o.object_id OR fk.referenced_object_id=o.object_id)
	AND NOT EXISTS (SELECT 1 FROM sys.security_predicates AS sp WHERE sp.target_object_id=o.object_id)
	AND NOT EXISTS (SELECT 1 FROM sys.sql_expression_dependencies AS sed WHERE sed.referenced_id=o.object_id AND sed.is_schema_bound_reference=1)",
        crate::sqlserver::USER_RELATIONS,
        crate::sqlserver::EXACT_OBJECT
    )
}

/// `sqlServerEditColumnProofBase`.
fn column_proof_base() -> String {
    format!(
        "SELECT c.name,c.column_id,c.system_type_id,c.user_type_id,c.max_length,c.precision,c.scale,c.is_nullable,c.is_identity,
	CAST(CASE WHEN c.is_hidden=0 AND c.is_computed=0 AND c.generated_always_type=0 AND c.encryption_type IS NULL AND c.is_masked=0 THEN 1 ELSE 0 END AS bit),
	CAST(CASE WHEN {} THEN 1 ELSE 0 END AS bit),
	CAST(CASE WHEN HAS_PERMS_BY_NAME(QUOTENAME(s.name)+N'.'+QUOTENAME(o.name),'OBJECT','UPDATE',QUOTENAME(c.name),'COLUMN')=1 THEN 1 ELSE 0 END AS bit),
	CAST(CASE WHEN EXISTS (SELECT 1 FROM sys.index_columns AS k JOIN sys.indexes AS i ON i.object_id=k.object_id AND i.index_id=k.index_id
	 WHERE k.object_id=c.object_id AND k.column_id=c.column_id AND k.key_ordinal>0 AND i.is_primary_key=1 AND i.is_disabled=0) THEN 1 ELSE 0 END AS bit),
	CAST(CASE WHEN EXISTS (SELECT 1 FROM sys.index_columns AS k WHERE k.object_id=c.object_id AND k.column_id=c.column_id AND k.index_id>0) THEN 1 ELSE 0 END AS bit)
	FROM sys.objects AS o JOIN sys.schemas AS s ON s.schema_id=o.schema_id JOIN sys.columns AS c ON c.object_id=o.object_id
	WHERE o.object_id=@object_id",
        crate::sqlserver::SELECT_PERMISSION
    )
}

/// `sqlServerEditColumnsQuery`: the statement and its arguments as name and text, after `object_id`.
fn columns_query(edit: &Edit) -> (String, Vec<(String, String)>) {
    let base = column_proof_base();
    if edit.changes.is_none() {
        let statement = format!(
            "{base} AND (CONVERT(varbinary(256),c.name)=CONVERT(varbinary(256),@key_name)
	 OR CONVERT(varbinary(256),c.name)=CONVERT(varbinary(256),@value_name)
	 OR CONVERT(varbinary(256),c.name)=CONVERT(varbinary(256),@version_name))"
        );
        let arguments = vec![
            ("key_name".into(), edit.key_column.clone()),
            ("value_name".into(), edit.column.clone()),
            ("version_name".into(), edit.rowversion_column.clone()),
        ];
        return (statement, arguments);
    }
    let mut predicates = vec!["CONVERT(varbinary(256),@key_name)".to_owned(), "CONVERT(varbinary(256),@version_name)".to_owned()];
    let mut arguments = vec![("key_name".into(), edit.key_column.clone()), ("version_name".into(), edit.rowversion_column.clone())];
    for (index, change) in edit.cell_changes().iter().enumerate() {
        let parameter = format!("value_name{index}");
        predicates.push(format!("CONVERT(varbinary(256),@{parameter})"));
        arguments.push((parameter, change.column.clone()));
    }
    (format!("{base} AND CONVERT(varbinary(256),c.name) IN ({})", predicates.join(",")), arguments)
}

// ---------------------------------------------------------------------------------------------------------------
// The table proof (`readSQLServerEditTable`).

/// One edited column's proof (`sqlServerEditCellProof`).
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[allow(non_snake_case)]
struct CellProof {
    ID: i64,
    Type: i64,
    TextWidth: i64,
    TextNullable: bool,
    DecimalPrecision: i64,
    DecimalScale: i64,
    DecimalNullable: bool,
}

fn is_zero(value: &i64) -> bool {
    *value == 0
}

fn not(value: &bool) -> bool {
    !*value
}

/// `sqlServerEditTable`, in Go's field order for the digest.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[allow(non_snake_case)]
struct Table {
    ID: i64,
    Created: String,
    Modified: String,
    KeyType: i64,
    ValueType: i64,
    KeyID: i64,
    ValueID: i64,
    VersionID: i64,
    #[serde(skip_serializing_if = "is_zero")]
    TextWidth: i64,
    #[serde(skip_serializing_if = "not")]
    TextNullable: bool,
    #[serde(skip_serializing_if = "is_zero")]
    DecimalPrecision: i64,
    #[serde(skip_serializing_if = "is_zero")]
    DecimalScale: i64,
    #[serde(skip_serializing_if = "not")]
    DecimalNullable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    Changes: Option<Vec<CellProof>>,
}

/// Why an edit stopped, before it becomes the reply's issue (`sqlServerEditFailure`).
#[derive(Debug)]
enum Stop {
    Denied,
    Stale,
    Unsupported,
    Privileges,
    /// The commit was sent and its outcome is unknown.
    Commit,
    Read(Issue),
}

impl From<Issue> for Stop {
    fn from(issue: Issue) -> Self {
        Self::Read(issue)
    }
}

impl From<Failure> for Stop {
    fn from(failure: Failure) -> Self {
        Self::Read(failure.issue())
    }
}

impl From<tds::Error> for Stop {
    fn from(error: tds::Error) -> Self {
        Failure::from(error).into()
    }
}

/// A value as `Scan` into `int` or `int64` reads it.
fn scan_int(value: &Value) -> Result<i64, Stop> {
    match value {
        Value::Int(number) => Ok(*number),
        _ => Err(Issue::Failed.into()),
    }
}

/// A value as `Scan` into `bool` reads it.
fn scan_bool(value: &Value) -> Result<bool, Stop> {
    match value {
        Value::Bool(flag) => Ok(*flag),
        Value::Int(number @ (0 | 1)) => Ok(*number == 1),
        _ => Err(Issue::Failed.into()),
    }
}

/// A value as `Scan` into `string` reads it.
fn scan_string(value: &Value) -> Result<String, Stop> {
    match value {
        Value::Text(text) => Ok(text.clone()),
        Value::Chars(bytes) | Value::Bytes(bytes) => Ok(String::from_utf8_lossy(bytes).into_owned()),
        Value::Int(number) => Ok(number.to_string()),
        _ => Err(Issue::Failed.into()),
    }
}

/// Every row of a statement's first result, the reply read to its end.
async fn query(conn: &mut Conn, sql: &str, arguments: &[(&str, Param<'_>)]) -> Result<Vec<Vec<Value>>, Stop> {
    conn.query(sql, arguments).await?;
    let mut rows = Vec::new();
    let mut results = 0;
    while let Some(token) = conn.next().await? {
        match token {
            Token::Columns(_) => results += 1,
            Token::Row(row) if results == 1 => rows.push(row),
            _ => {}
        }
    }
    Ok(rows)
}

/// `sqlServerEditIntegerFits`.
fn integer_fits(system_type: i64, value: i64) -> bool {
    match system_type {
        52 => i16::try_from(value).is_ok(),
        56 => i32::try_from(value).is_ok(),
        127 => true,
        _ => false,
    }
}

/// `sqlServerEditTextFits`: the text in `width` bytes of UTF-16.
fn text_fits(text: Option<&str>, width: i64, nullable: bool) -> bool {
    match text {
        None => nullable,
        Some(text) => text.encode_utf16().count() as i64 * 2 <= width,
    }
}

/// `sqlServerEditDecimalFits`.
fn decimal_fits(value: Option<&str>, precision: i64, scale: i64, nullable: bool) -> bool {
    match value {
        None => nullable,
        Some(value) => crate::sqlserver_select::decimal_shape(value).is_some_and(|(whole, fraction)| fraction == scale && whole <= precision - scale),
    }
}

impl Cell {
    /// `fitColumn`.
    fn fits(&self, system_type: i64, max_length: i64, precision: i64, scale: i64, nullable: bool) -> bool {
        if let Some(text) = &self.text {
            return system_type == 231
                && (2..=8000).contains(&max_length)
                && max_length % 2 == 0
                && text_fits(text.before.as_deref(), max_length, nullable)
                && text_fits(text.after.as_deref(), max_length, nullable);
        }
        if let Some(decimal) = &self.decimal {
            return (system_type == 106 || system_type == 108)
                && (1..=38).contains(&precision)
                && (0..=precision).contains(&scale)
                && decimal_fits(decimal.before.as_deref(), precision, scale, nullable)
                && decimal_fits(decimal.after.as_deref(), precision, scale, nullable);
        }
        integer_fits(system_type, self.before) && integer_fits(system_type, self.after)
    }
}

async fn read_table(conn: &mut Conn, request: &Request, values: &Values) -> Result<Table, Stop> {
    let permitted = query(conn, PERMISSION_PROOF, &[]).await?;
    let permitted = permitted.first().and_then(|row| row.first()).ok_or(Stop::Read(Issue::Failed))?;
    if !scan_bool(permitted)? {
        return Err(Stop::Privileges);
    }
    let object = &request.object;
    let rows = query(conn, &table_proof(), &[("schema", Param::Text(&object.schema)), ("name", Param::Text(&object.name)), ("kind", Param::Text("U"))]).await?;
    let Some(row) = rows.first() else { return Err(Stop::Unsupported) };
    let [id, created, modified, keys] = row.as_slice() else { return Err(Issue::Failed.into()) };
    let mut table = Table { ID: scan_int(id)?, Created: scan_string(created)?, Modified: scan_string(modified)?, ..Table::default() };
    if table.ID <= 0 || table.Created.is_empty() || table.Modified.is_empty() || scan_int(keys)? != 1 {
        return Err(Stop::Unsupported);
    }
    let edit = request.edit.as_ref().ok_or(Stop::Unsupported)?;
    let changes = edit.cell_changes();
    if changes.len() != values.cells.len() {
        return Err(Stop::Unsupported);
    }
    let slots: HashMap<&str, usize> = changes.iter().enumerate().map(|(index, change)| (change.column.as_str(), index)).collect();
    let mut proofs = vec![CellProof::default(); changes.len()];
    let (statement, names) = columns_query(edit);
    let mut arguments = vec![("object_id", Param::Int(table.ID))];
    arguments.extend(names.iter().map(|(name, value)| (name.as_str(), Param::Text(value))));
    for row in query(conn, &statement, &arguments).await? {
        let [name, column_id, system_type, user_type, max_length, precision, scale, nullable, identity, ordinary, readable, writable, primary, indexed] =
            row.as_slice()
        else {
            return Err(Issue::Failed.into());
        };
        let name = scan_string(name)?;
        let (column_id, system_type, user_type) = (scan_int(column_id)?, scan_int(system_type)?, scan_int(user_type)?);
        let (max_length, precision, scale) = (scan_int(max_length)?, scan_int(precision)?, scan_int(scale)?);
        let (nullable, identity, ordinary) = (scan_bool(nullable)?, scan_bool(identity)?, scan_bool(ordinary)?);
        let (readable, writable, primary, indexed) = (scan_bool(readable)?, scan_bool(writable)?, scan_bool(primary)?, scan_bool(indexed)?);
        let slot = slots.get(name.as_str()).copied();
        if !readable || slot.is_some() && !writable {
            return Err(Stop::Privileges);
        }
        if column_id <= 0 || !ordinary || user_type != system_type {
            return Err(Stop::Unsupported);
        }
        if name == edit.key_column {
            if table.KeyID != 0 || !primary || nullable || !integer_fits(system_type, values.key) {
                return Err(Stop::Unsupported);
            }
            (table.KeyID, table.KeyType) = (column_id, system_type);
        } else if name == edit.rowversion_column {
            if table.VersionID != 0 || system_type != 189 || max_length != 8 || indexed || nullable {
                return Err(Stop::Unsupported);
            }
            table.VersionID = column_id;
        } else {
            // A column that is none of these is in no slot: Go reads it as the first change's.
            let index = slot.unwrap_or_default();
            if slot.is_none() || proofs[index].ID != 0 || identity || indexed {
                return Err(Stop::Unsupported);
            }
            let cell = &values.cells[index];
            if !cell.fits(system_type, max_length, precision, scale, nullable) {
                return Err(Stop::Unsupported);
            }
            let mut proof = CellProof { ID: column_id, Type: system_type, ..CellProof::default() };
            if cell.text.is_some() {
                (proof.TextWidth, proof.TextNullable) = (max_length, nullable);
            }
            if cell.decimal.is_some() {
                (proof.DecimalPrecision, proof.DecimalScale, proof.DecimalNullable) = (precision, scale, nullable);
            }
            proofs[index] = proof;
        }
    }
    if table.KeyID == 0 || table.VersionID == 0 || proofs.iter().any(|proof| proof.ID == 0) {
        return Err(Stop::Unsupported);
    }
    if edit.changes.is_some() {
        table.Changes = Some(proofs);
    } else {
        let proof = &proofs[0];
        (table.ValueID, table.ValueType) = (proof.ID, proof.Type);
        (table.TextWidth, table.TextNullable) = (proof.TextWidth, proof.TextNullable);
        (table.DecimalPrecision, table.DecimalScale, table.DecimalNullable) = (proof.DecimalPrecision, proof.DecimalScale, proof.DecimalNullable);
    }
    Ok(table)
}

// ---------------------------------------------------------------------------------------------------------------
// The row (`readSQLServerEditRow`, `verifySQLServerEditRow`).

/// `matchesSQLServerEditText`: NULL, or the exact UTF-16 code units, empty text being an empty value.
fn matches_text(observed: &Value, expected: Option<&str>) -> bool {
    match (observed, expected) {
        (Value::Null, None) => true,
        (Value::Bytes(raw), Some(expected)) => crate::tds::utf16(expected) == *raw,
        _ => false,
    }
}

/// `matchesSQLServerEditDecimal`.
fn matches_decimal(observed: &Value, expected: Option<&str>) -> bool {
    match (observed, expected) {
        (Value::Null, None) => true,
        (Value::Text(text), Some(expected)) => text == expected,
        (Value::Chars(bytes), Some(expected)) => bytes == expected.as_bytes(),
        _ => false,
    }
}

impl Cell {
    /// `matches`: the reviewed value before the change, or after it.
    fn matches(&self, observed: &Value, applied: bool) -> Result<bool, Stop> {
        if let Some(nullable) = self.nullable() {
            let expected = if applied { nullable.after.as_deref() } else { nullable.before.as_deref() };
            // Scanning into `any` keeps the value's own type.
            return Ok(if self.decimal.is_some() { matches_decimal(observed, expected) } else { matches_text(observed, expected) });
        }
        let expected = if applied { self.after } else { self.before };
        match observed {
            Value::Null => Ok(false),
            value => Ok(scan_int(value)? == expected),
        }
    }
}

/// The row a statement returns must be the one reviewed: the key, each cell before or after the change, and a
/// `rowversion` the same before the change and another after it.
async fn verify_row(conn: &mut Conn, statement: &str, values: &Values, applied: bool, arguments: &[(&str, Param<'_>)]) -> Result<(), Stop> {
    conn.query(statement, arguments).await?;
    let mut rows = Vec::new();
    let mut results = 0;
    let mut stale = false;
    while let Some(token) = conn.next().await? {
        match token {
            Token::Columns(_) => {
                results += 1;
                // A second result set.
                stale |= results > 1;
            }
            Token::Row(row) if results == 1 => {
                stale |= !rows.is_empty();
                rows.push(row);
            }
            _ => {}
        }
    }
    let Some(row) = rows.first() else { return Err(Stop::Stale) };
    if row.len() != values.cells.len() + 2 {
        return Err(Issue::Failed.into());
    }
    let key = match &row[0] {
        Value::Null => return Err(Issue::Failed.into()),
        value => scan_int(value)?,
    };
    let row_version = match &row[row.len() - 1] {
        Value::Null => Vec::new(),
        Value::Bytes(bytes) => bytes.clone(),
        _ => return Err(Issue::Failed.into()),
    };
    if stale || key != values.key || row_version.len() != 8 || (row_version == values.row_version) == applied {
        return Err(Stop::Stale);
    }
    for (cell, observed) in values.cells.iter().zip(&row[1..]) {
        if !cell.matches(observed, applied)? {
            return Err(Stop::Stale);
        }
    }
    Ok(())
}

async fn read_row(conn: &mut Conn, request: &Request, table: &Table, values: &Values, locked: bool) -> Result<(), Stop> {
    let edit = request.edit.as_ref().ok_or(Stop::Unsupported)?;
    let relation = format!("{}.{}", quote(&request.object.schema), quote(&request.object.name));
    let statement = read_sql(&request.object, edit, locked);
    verify_row(conn, &statement, values, false, &[("key", Param::Int(values.key)), ("relation", Param::Text(&relation)), ("object_id", Param::Int(table.ID))])
        .await
}

// ---------------------------------------------------------------------------------------------------------------
// Review and apply.

/// `digestSQLServerEdit`.
fn digest(request: &Request, table: &Table, statement: &str) -> Result<String, Stop> {
    #[derive(Serialize)]
    #[allow(non_snake_case)]
    struct Input<'a> {
        Source: crate::data::LayoutSource<'a>,
        Trust: [u8; 32],
        Object: &'a Object,
        Table: &'a Table,
        Operation: Edit,
        Statement: &'a str,
    }
    let mut edit = request.edit.clone().ok_or(Stop::Unsupported)?;
    edit.digest.clear();
    let trust: [u8; 32] = Sha256::digest(request.source.ca_certificate_pem.as_deref().unwrap_or_default().as_bytes()).into();
    let input = Input {
        Source: crate::data::LayoutSource::of(&request.source, false),
        Trust: trust,
        Object: &request.object,
        Table: table,
        Operation: edit,
        Statement: statement,
    };
    let encoded = crate::json::go_encode(&input).map_err(|_| Stop::Read(Issue::Failed))?;
    let mut hasher = Sha256::new();
    hasher.update(b"codeyard-sqlserver-row-review-v1\0");
    hasher.update(encoded.as_bytes());
    Ok(hasher.finalize().iter().map(|byte| format!("{byte:02x}")).collect())
}

/// `nativeDataIssue`: the code of a SQL Server edit's issue.
#[derive(Debug, Serialize)]
pub struct EditIssue {
    pub(crate) code: &'static str,
}

/// `sqlServerEditReceipt`.
#[derive(Debug, Serialize)]
pub struct Receipt {
    #[serde(skip_serializing_if = "String::is_empty")]
    digest: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    statement: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    applied: bool,
}

async fn review(conn: &mut Conn, request: &Request, values: &Values) -> Result<Receipt, Stop> {
    let before = read_table(conn, request, values).await?;
    read_row(conn, request, &before, values, false).await?;
    let after = read_table(conn, request, values).await?;
    if before != after {
        return Err(Stop::Stale);
    }
    let edit = request.edit.as_ref().ok_or(Stop::Unsupported)?;
    let statement = update_sql(&request.object, edit);
    let digest = digest(request, &after, &statement)?;
    Ok(Receipt { digest, statement, applied: false })
}

/// `afterArgument`.
fn after_argument(cell: &Cell) -> Param<'_> {
    match cell.nullable() {
        None => Param::Int(cell.after),
        Some(Nullable { after: None, .. }) => Param::Null,
        Some(Nullable { after: Some(text), .. }) => Param::Text(text),
    }
}

async fn apply(conn: &mut Conn, request: &Request, values: &Values, allowed: &dyn Fn() -> bool, committing: &std::cell::Cell<bool>) -> Result<Receipt, Stop> {
    query(conn, "SET XACT_ABORT ON; SET LOCK_TIMEOUT 4000", &[]).await?;
    conn.begin_serializable().await?;
    let before = read_table(conn, request, values).await?;
    read_row(conn, request, &before, values, true).await?;
    let locked = read_table(conn, request, values).await?;
    let edit = request.edit.as_ref().ok_or(Stop::Unsupported)?;
    let statement = update_sql(&request.object, edit);
    if before != locked || digest(request, &locked, &statement)? != edit.digest {
        return Err(Stop::Stale);
    }
    if !allowed() {
        return Err(Stop::Denied);
    }
    let names: Vec<String> = (0..values.cells.len()).map(|index| edit.value_argument(index)).collect();
    let mut arguments: Vec<(&str, Param<'_>)> = names.iter().zip(&values.cells).map(|(name, cell)| (name.as_str(), after_argument(cell))).collect();
    arguments.push(("key", Param::Int(values.key)));
    arguments.push(("rowversion", Param::Bytes(&values.row_version)));
    verify_row(conn, &statement, values, true, &arguments).await?;
    // OUTPUT may return a row even when the statement or the transaction was aborted: only an active outer
    // transaction is committed.
    let committable = query(conn, "SELECT CONVERT(bit,CASE WHEN XACT_STATE()=1 AND @@TRANCOUNT=1 THEN 1 ELSE 0 END)", &[]).await?;
    if !scan_bool(committable.first().and_then(|row| row.first()).ok_or(Stop::Read(Issue::Failed))?)? {
        return Err(Stop::Stale);
    }
    if !allowed() {
        return Err(Stop::Denied);
    }
    committing.set(true);
    conn.commit().await.map_err(|_| Stop::Commit)?;
    Ok(Receipt { digest: String::new(), statement: String::new(), applied: true })
}

/// Runs a valid request on a verified session of SQL Server 2022 or later within the operation's budget.
async fn execute(request: &Request, values: &Values, allowed: &dyn Fn() -> bool) -> Result<Receipt, Stop> {
    if !allowed() {
        return Err(Stop::Denied);
    }
    let deadline = std::time::Instant::now() + BUDGET;
    let mut limits = crate::postgres::Limits::new(deadline, true);
    let committing = std::cell::Cell::new(false);
    let mut session = None;
    let result = limits
        .run(async {
            session = Some(crate::sqlserver::connect_verified(&request.source).await?);
            let session = session.as_mut().ok_or(Stop::Read(Issue::Failed))?;
            let (major, minor) = session.version.split_once('.').unzip();
            if major.and_then(|major| major.parse::<i64>().ok()).is_none_or(|major| major < 16) || minor.is_none() {
                return Err(Stop::Unsupported);
            }
            if request.operation == REVIEW {
                review(&mut session.conn, request, values).await
            } else {
                apply(&mut session.conn, request, values, allowed, &committing).await
            }
        })
        .await;
    // A budget or a cancellation that ends the work after the commit was sent leaves its outcome unknown.
    let result = match result {
        Err(Stop::Read(Issue::Timeout | Issue::Cancelled)) if committing.get() => Err(Stop::Commit),
        result => result,
    };
    if let Some(session) = session
        && !matches!(result, Err(Stop::Read(Issue::Timeout | Issue::Cancelled)) | Err(Stop::Commit))
    {
        session.conn.close().await;
    }
    result
}

/// The reply to a SQL Server edit request, which is never left to Go: every request it cannot decode or validate is
/// `invalid_request`.
pub(crate) async fn answer(operation: &str, input: &[u8]) -> crate::request::Reply {
    answer_with(operation, input, &|request| {
        crate::policy::sqlserver_row_write(&request.source, &request.edit.as_ref().map(|edit| edit.environment.clone()).unwrap_or_default())
    })
    .await
}

async fn answer_with(operation: &str, input: &[u8], policy: &dyn Fn(&Request) -> bool) -> crate::request::Reply {
    use crate::request::Reply;
    let Some(request) = decode(input).filter(|request| request.operation == operation) else { return Reply::sqlserver_edit_issue("invalid_request") };
    let Some(values) = validate(&request) else { return Reply::sqlserver_edit_issue("invalid_request") };
    let allowed = || policy(&request);
    match execute(&request, &values, &allowed).await {
        Ok(receipt) => Reply::sqlserver_edit(receipt),
        Err(Stop::Denied) => Reply::policy_denied(),
        Err(Stop::Commit) => Reply::sqlserver_edit_issue("commit_unconfirmed"),
        Err(Stop::Stale) => Reply::sqlserver_edit_issue("stale"),
        Err(Stop::Unsupported) => Reply::sqlserver_edit_issue("unsupported"),
        Err(Stop::Privileges | Stop::Read(Issue::PermissionDenied)) => Reply::sqlserver_edit_issue("requires_review_privileges"),
        Err(Stop::Read(Issue::Cancelled)) => Reply::sqlserver_edit_issue("cancelled"),
        Err(Stop::Read(_)) => Reply::sqlserver_edit_issue("rejected"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BODY: &str = r#"{"operation":"native-sqlserver-row-review","source":{"engine":"sqlserver","host":"localhost","port":1433,"database":"fixture","user":"writer","password":"fixture-secret","read_only":true},"object":{"schema":"demo","name":"data","kind":"table"},"native_sqlserver_edit":{"environment":"staging","key_column":"id","column":"qty] --","rowversion_column":"rv","key":"-1","before":"7","after":"12","rowversion":"00000000000ab005"}}"#;

    #[test]
    fn the_go_digest_and_statements() {
        let request = decode(BODY.as_bytes()).unwrap();
        let values = validate(&request).unwrap();
        assert_eq!((values.key, values.cells.len(), values.cells[0].before, values.cells[0].after), (-1, 1, 7, 12));
        let edit = request.edit.as_ref().unwrap();
        let statement = update_sql(&request.object, edit);
        assert_eq!(
            statement,
            "UPDATE [demo].[data] SET [qty]] --]=@value OUTPUT INSERTED.[id],INSERTED.[qty]] --],INSERTED.[rv] WHERE [id]=@key AND [rv]=@rowversion"
        );
        let locked = read_sql(&request.object, edit, true);
        assert!(locked.contains("[demo].[data] WITH (TABLOCKX,HOLDLOCK)") && locked.contains("[id]=@key AND OBJECT_ID(@relation,N'U')=@object_id"));
        let table = Table {
            ID: 42,
            Created: "2026-01-01".into(),
            Modified: "2026-01-01".into(),
            KeyType: 56,
            ValueType: 56,
            KeyID: 1,
            ValueID: 2,
            VersionID: 3,
            ..Table::default()
        };
        assert_eq!(digest(&request, &table, &statement).unwrap(), "c6ceb578a5ad9071448a33215f5343017b8180acd31036781306a93952a1f90b");
    }

    #[test]
    fn the_go_proofs() {
        assert_eq!(
            table_proof(),
            "SELECT o.object_id,CONVERT(varchar(33),o.create_date,126),CONVERT(varchar(33),o.modify_date,126),\n\t(SELECT COUNT(*) FROM sys.indexes AS i JOIN sys.index_columns AS k ON k.object_id=i.object_id AND k.index_id=i.index_id\n\t WHERE i.object_id=o.object_id AND i.is_primary_key=1 AND i.is_disabled=0 AND i.is_hypothetical=0 AND k.key_ordinal>0)\n\tFROM sys.tables AS o JOIN sys.schemas AS s ON s.schema_id=o.schema_id WHERE o.type IN ('U','V') AND o.is_ms_shipped=0\n\tAND s.name NOT IN (N'sys',N'INFORMATION_SCHEMA') AND CONVERT(varbinary(256),s.name)=CONVERT(varbinary(256),@schema)\n\tAND CONVERT(varbinary(256),o.name)=CONVERT(varbinary(256),@name)\n\tAND o.type=@kind\n\tAND DB_ID()>4 AND o.is_external=0 AND o.is_filetable=0 AND o.is_memory_optimized=0 AND o.temporal_type=0\n\tAND o.ledger_type=0 AND o.is_node=0 AND o.is_edge=0 AND o.is_remote_data_archive_enabled=0\n\tAND o.is_replicated=0 AND o.is_merge_published=0 AND o.is_sync_tran_subscribed=0 AND o.is_tracked_by_cdc=0\n\tAND EXISTS (SELECT 1 FROM sys.databases AS d WHERE d.database_id=DB_ID() AND d.is_read_only=0 AND d.delayed_durability<>2)\n\tAND NOT EXISTS (SELECT 1 FROM sys.computed_columns AS cc WHERE cc.object_id=o.object_id)\n\tAND NOT EXISTS (SELECT 1 FROM sys.check_constraints AS ck WHERE ck.parent_object_id=o.object_id)\n\tAND NOT EXISTS (SELECT 1 FROM sys.triggers AS tr WHERE tr.parent_id=o.object_id AND tr.is_disabled=0)\n\tAND NOT EXISTS (SELECT 1 FROM sys.foreign_keys AS fk WHERE fk.parent_object_id=o.object_id OR fk.referenced_object_id=o.object_id)\n\tAND NOT EXISTS (SELECT 1 FROM sys.security_predicates AS sp WHERE sp.target_object_id=o.object_id)\n\tAND NOT EXISTS (SELECT 1 FROM sys.sql_expression_dependencies AS sed WHERE sed.referenced_id=o.object_id AND sed.is_schema_bound_reference=1)"
        );
        let single = Edit { column: "v".into(), ..Edit::default() };
        assert_eq!(
            columns_query(&single).0,
            "SELECT c.name,c.column_id,c.system_type_id,c.user_type_id,c.max_length,c.precision,c.scale,c.is_nullable,c.is_identity,\n\tCAST(CASE WHEN c.is_hidden=0 AND c.is_computed=0 AND c.generated_always_type=0 AND c.encryption_type IS NULL AND c.is_masked=0 THEN 1 ELSE 0 END AS bit),\n\tCAST(CASE WHEN HAS_PERMS_BY_NAME(QUOTENAME(s.name)+N'.'+QUOTENAME(o.name),'OBJECT','SELECT',QUOTENAME(c.name),'COLUMN')=1 THEN 1 ELSE 0 END AS bit),\n\tCAST(CASE WHEN HAS_PERMS_BY_NAME(QUOTENAME(s.name)+N'.'+QUOTENAME(o.name),'OBJECT','UPDATE',QUOTENAME(c.name),'COLUMN')=1 THEN 1 ELSE 0 END AS bit),\n\tCAST(CASE WHEN EXISTS (SELECT 1 FROM sys.index_columns AS k JOIN sys.indexes AS i ON i.object_id=k.object_id AND i.index_id=k.index_id\n\t WHERE k.object_id=c.object_id AND k.column_id=c.column_id AND k.key_ordinal>0 AND i.is_primary_key=1 AND i.is_disabled=0) THEN 1 ELSE 0 END AS bit),\n\tCAST(CASE WHEN EXISTS (SELECT 1 FROM sys.index_columns AS k WHERE k.object_id=c.object_id AND k.column_id=c.column_id AND k.index_id>0) THEN 1 ELSE 0 END AS bit)\n\tFROM sys.objects AS o JOIN sys.schemas AS s ON s.schema_id=o.schema_id JOIN sys.columns AS c ON c.object_id=o.object_id\n\tWHERE o.object_id=@object_id AND (CONVERT(varbinary(256),c.name)=CONVERT(varbinary(256),@key_name)\n\t OR CONVERT(varbinary(256),c.name)=CONVERT(varbinary(256),@value_name)\n\t OR CONVERT(varbinary(256),c.name)=CONVERT(varbinary(256),@version_name))"
        );
        assert_eq!(
            PERMISSION_PROOF,
            "SELECT CONVERT(bit,CASE WHEN\n\tHAS_PERMS_BY_NAME(NULL,'DATABASE','VIEW DEFINITION')=1\n\tAND HAS_PERMS_BY_NAME(N'sys.sql_expression_dependencies','OBJECT','SELECT')=1\n\tAND NOT EXISTS (SELECT 1 FROM sys.database_permissions AS p\n\t\tJOIN sys.user_token AS u ON u.principal_id=p.grantee_principal_id\n\t\tWHERE p.state='D' AND p.permission_name IN ('VIEW DEFINITION','VIEW SECURITY DEFINITION','CONTROL'))\n\tTHEN 1 ELSE 0 END)"
        );
    }

    #[test]
    fn the_go_digests_of_text_decimal_and_batch_edits() {
        let bodies = [
            format!(r#"{{"operation":"native-sqlserver-row-apply","source":{{"engine":"sqlserver","host":"db.example","port":1433,"database":"fixture","user":"writer","password":"pw","ca_certificate_pem":"-----BEGIN <x>-----","read_only":false}},"object":{{"schema":"demo","name":"da<ta>","kind":"table"}},"native_sqlserver_edit":{{"environment":"development","key_column":"id","column":"note","rowversion_column":"rv","key":"5","text_values":{{"before":null,"after":"a<b>&ü"}},"rowversion":"0000000000000001","digest":"{}"}}}}"#, "a".repeat(64)),
            r#"{"operation":"native-sqlserver-row-review","source":{"engine":"sqlserver","host":"db.example","port":1433,"database":"fixture","user":"writer","password":"pw","read_only":true},"object":{"schema":"demo","name":"data","kind":"table"},"native_sqlserver_edit":{"environment":"staging","key_column":"id","column":"price","rowversion_column":"rv","key":"5","decimal_values":{"before":"-1.50","after":null},"rowversion":"0000000000000001"}}"#.to_owned(),
            r#"{"operation":"native-sqlserver-row-review","source":{"engine":"sqlserver","host":"db.example","port":1433,"database":"fixture","user":"writer","password":"pw","read_only":true},"object":{"schema":"demo","name":"data","kind":"table"},"native_sqlserver_edit":{"environment":"staging","key_column":"id","rowversion_column":"rv","key":"5","rowversion":"0000000000000001","changes":[{"column":"qty","before":"1","after":"2"},{"column":"note","text_values":{"before":"","after":null}},{"column":"price","decimal_values":{"before":null,"after":"3"}}]}}"#.to_owned(),
        ];
        let tables = [
            Table {
                ID: 7,
                Created: "2026-01-01T00:00:00".into(),
                Modified: "2026-01-02T00:00:00.123".into(),
                KeyType: 127,
                ValueType: 231,
                KeyID: 1,
                ValueID: 2,
                VersionID: 3,
                TextWidth: 80,
                TextNullable: true,
                ..Table::default()
            },
            Table {
                ID: 7,
                Created: "c".into(),
                Modified: "m".into(),
                KeyType: 56,
                ValueType: 106,
                KeyID: 1,
                ValueID: 4,
                VersionID: 3,
                DecimalPrecision: 9,
                DecimalScale: 2,
                DecimalNullable: true,
                ..Table::default()
            },
            Table {
                ID: 7,
                Created: "c".into(),
                Modified: "m".into(),
                KeyType: 52,
                KeyID: 1,
                VersionID: 3,
                Changes: Some(vec![
                    CellProof { ID: 2, Type: 56, ..CellProof::default() },
                    CellProof { ID: 5, Type: 231, TextWidth: 8000, TextNullable: true, ..CellProof::default() },
                    CellProof { ID: 6, Type: 108, DecimalPrecision: 38, DecimalScale: 0, DecimalNullable: true, ..CellProof::default() },
                ]),
                ..Table::default()
            },
        ];
        let digests = [
            "6167433bfa2a70e0fe3df31eccbc47b1e9b8628c508023ada663e5fa1b31f85b",
            "575718b0d0a43d289605e1379a6eae0f9c63bd86b316b20576fe02059e70032b",
            "07f22a632c1a5679e7960d6d4b9400fa256c7dca829e4abf77728c88d7ea40c8",
        ];
        let updates = [
            "UPDATE [demo].[da<ta>] SET [note]=@value OUTPUT INSERTED.[id],CONVERT(varbinary(8000),INSERTED.[note]),INSERTED.[rv] WHERE [id]=@key AND [rv]=@rowversion",
            "UPDATE [demo].[data] SET [price]=@value OUTPUT INSERTED.[id],CONVERT(varchar(82),INSERTED.[price]),INSERTED.[rv] WHERE [id]=@key AND [rv]=@rowversion",
            "UPDATE [demo].[data] SET [qty]=@value0,[note]=@value1,[price]=@value2 OUTPUT INSERTED.[id],INSERTED.[qty],CONVERT(varbinary(8000),INSERTED.[note]),CONVERT(varchar(82),INSERTED.[price]),INSERTED.[rv] WHERE [id]=@key AND [rv]=@rowversion",
        ];
        let reads = [
            "SELECT [id],CONVERT(varbinary(8000),[note]),[rv] FROM [demo].[da<ta>] WHERE [id]=@key AND OBJECT_ID(@relation,N'U')=@object_id OPTION (EXPAND VIEWS)",
            "SELECT [id],CONVERT(varchar(82),[price]),[rv] FROM [demo].[data] WHERE [id]=@key AND OBJECT_ID(@relation,N'U')=@object_id OPTION (EXPAND VIEWS)",
            "SELECT [id],[qty],CONVERT(varbinary(8000),[note]),CONVERT(varchar(82),[price]),[rv] FROM [demo].[data] WHERE [id]=@key AND OBJECT_ID(@relation,N'U')=@object_id OPTION (EXPAND VIEWS)",
        ];
        let tails = [
            " AND (CONVERT(varbinary(256),c.name)=CONVERT(varbinary(256),@key_name)\n\t OR CONVERT(varbinary(256),c.name)=CONVERT(varbinary(256),@value_name)\n\t OR CONVERT(varbinary(256),c.name)=CONVERT(varbinary(256),@version_name))",
            " AND (CONVERT(varbinary(256),c.name)=CONVERT(varbinary(256),@key_name)\n\t OR CONVERT(varbinary(256),c.name)=CONVERT(varbinary(256),@value_name)\n\t OR CONVERT(varbinary(256),c.name)=CONVERT(varbinary(256),@version_name))",
            " AND CONVERT(varbinary(256),c.name) IN (CONVERT(varbinary(256),@key_name),CONVERT(varbinary(256),@version_name),CONVERT(varbinary(256),@value_name0),CONVERT(varbinary(256),@value_name1),CONVERT(varbinary(256),@value_name2))",
        ];
        let base = column_proof_base();
        for (index, body) in bodies.iter().enumerate() {
            let request = decode(body.as_bytes()).unwrap();
            assert!(validate(&request).is_some(), "{index}");
            let edit = request.edit.as_ref().unwrap();
            let statement = update_sql(&request.object, edit);
            assert_eq!(statement, updates[index]);
            assert_eq!(read_sql(&request.object, edit, false), reads[index]);
            assert_eq!(columns_query(edit).0.strip_prefix(base.as_str()).unwrap(), tails[index]);
            assert_eq!(digest(&request, &tables[index], &statement).unwrap(), digests[index], "{index}");
        }
    }

    #[test]
    fn requests_are_refused_as_go_refuses_them() {
        let refused = |from: &str, to: &str| {
            assert_eq!(BODY.matches(from).count(), 1, "{from}");
            let body = BODY.replacen(from, to, 1);
            decode(body.as_bytes()).and_then(|request| validate(&request)).is_none()
        };
        assert!(refused(",\"read_only\":true", ""));
        assert!(refused("\"read_only\":true", "\"read_only\":false,\"read_only\":true"));
        assert!(refused("\"after\":\"12\"", "\"after\":\"10\",\"after\":\"12\""));
        assert!(refused("\"object\":", "\"sql\":\"SELECT 1\",\"object\":"));
        assert!(refused("\"after\":\"12\"", "\"after\":null"));
        assert!(refused("\"after\":\"12\"", "\"after\":12"));
        assert!(refused("\"after\":\"12\"", "\"after\":\"012\""));
        assert!(refused("\"after\":\"12\"", "\"after\":\"7\""));
        assert!(refused("\"after\":\"12\"", "\"after\":\"+12\""));
        assert!(refused("\"key\":\"-1\"", "\"key\":\"-0\""));
        assert!(refused("00000000000ab005", "00000000000AB005"));
        assert!(refused("\"read_only\":true", "\"read_only\":false"));
        assert!(refused("\"kind\":\"table\"", "\"kind\":\"view\""));
        assert!(!refused("\"after\":\"12\"", "\"after\":\"-9223372036854775808\""));
        assert!(!refused("\"before\":\"7\",\"after\":\"12\"", "\"text_values\":{\"before\":null,\"after\":\"\"}"));
        assert!(refused("\"before\":\"7\",\"after\":\"12\"", "\"text_values\":{\"before\":null}"));
        assert!(refused("\"before\":\"7\",\"after\":\"12\"", "\"text_values\":{\"before\":null,\"after\":null}"));
        assert!(!refused("\"before\":\"7\",\"after\":\"12\"", "\"decimal_values\":{\"before\":\"-1.50\",\"after\":null}"));
        assert!(refused("\"before\":\"7\",\"after\":\"12\"", "\"decimal_values\":{\"before\":\"-0.00\",\"after\":null}"));
        assert!(
            refused(
                "\"column\":\"qty] --\",",
                "\"changes\":[{\"column\":\"a\",\"before\":\"1\",\"after\":\"2\"},{\"column\":\"A\",\"before\":\"1\",\"after\":\"2\"}],"
            ) && refused("\"before\":\"7\",\"after\":\"12\",", "")
        );
    }
}
