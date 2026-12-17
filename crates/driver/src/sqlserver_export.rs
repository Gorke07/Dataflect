//! `native-export-csv` and `native-export-jsonl` for SQL Server (`sqlserver_export.go`): the editor's SELECT or a
//! table with the grid's settings, read through a statement that withholds rows too large to export, then written
//! as go-mssqldb's values reach `streamCSV` and `streamJSONLWithOptions`. The frames are those of [`crate::export`].

use crate::export::{self, Exit, Format, Frames, Rows};
use crate::issue::Issue;
use crate::source::Source;
use crate::sqlserver_select::{ExportBrowse, Prepared, SENTINEL, Select, build_export, prepare};
use crate::tds::{self, Token, Value};

/// The types whose bytes a CSV refuses (`encodeCSVCell`).
const CSV_BINARY: &[&str] = &["BYTEA", "BINARY", "VARBINARY", "BLOB", "MEDIUMBLOB", "LONGBLOB", "TINYBLOB", "BIT"];
/// The types JSON Lines writes as base64 and a guarded CSV as `\B` and hex (`jsonlBinaryType`).
const BINARY: &[&str] = &["BYTEA", "BINARY", "VARBINARY", "BLOB", "MEDIUMBLOB", "LONGBLOB", "TINYBLOB", "BIT", "GEOMETRY", "VECTOR"];

/// `jsonlExactNumber`.
fn exact_number(type_name: &str) -> bool {
    matches!(type_name, "NUMERIC" | "DECIMAL" | "UNSIGNED BIGINT")
}

/// A Go string's bytes as `encoding/json` writes them: each byte that is not UTF-8 becomes U+FFFD.
fn go_lossy(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len());
    for chunk in bytes.utf8_chunks() {
        text.push_str(chunk.valid());
        for _ in chunk.invalid() {
            text.push('\u{fffd}');
        }
    }
    text
}

/// The text of a value Go holds as a string or bytes.
fn string_bytes(value: &Value) -> Option<&[u8]> {
    match value {
        Value::Text(text) => Some(text.as_bytes()),
        Value::Chars(bytes) | Value::Bytes(bytes) => Some(bytes),
        _ => None,
    }
}

/// `encodeCSVCell` and `protectExportCSVCell` of one value, after the guarded export's `\B` for binary bytes.
fn csv_cell(value: &Value, type_name: &str) -> Result<String, Issue> {
    if let Value::Bytes(bytes) = value
        && BINARY.contains(&type_name)
    {
        let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
        return Ok(format!("\\B{hex}"));
    }
    let encoded = match value {
        Value::Null => return Ok("\\N".to_owned()),
        Value::Bytes(_) if CSV_BINARY.contains(&type_name) => return Err(Issue::Failed),
        Value::Text(text) => export::csv_text(text)?,
        Value::Chars(bytes) | Value::Bytes(bytes) => export::csv_text(std::str::from_utf8(bytes).map_err(|_| Issue::Failed)?)?,
        Value::Time(time) => export::csv_text(&time.rfc3339())?,
        Value::Int(number) => export::csv_text(&number.to_string())?,
        Value::Float(number) => export::csv_text(&export::go_float(*number))?,
        Value::Bool(flag) => export::csv_text(if *flag { "true" } else { "false" })?,
    };
    if let Some(bytes) = string_bytes(value) {
        let text = String::from_utf8_lossy(bytes);
        if export::formula(&text) && !(exact_number(type_name) && crate::data::json_number(&text)) {
            return export::csv_text(&format!("'{text}"));
        }
    }
    Ok(encoded)
}

/// `writeJSONLValue` of one value.
fn json_value(line: &mut String, value: &Value, type_name: &str) -> Result<(), Issue> {
    let bytes = match value {
        Value::Null => {
            line.push_str("null");
            return Ok(());
        }
        Value::Bool(flag) => {
            line.push_str(if *flag { "true" } else { "false" });
            return Ok(());
        }
        Value::Int(number) => {
            line.push_str(&number.to_string());
            return Ok(());
        }
        Value::Float(number) => {
            line.push_str(&export::json_float(*number)?);
            return Ok(());
        }
        Value::Time(time) => {
            // `Time.MarshalJSON` refuses years outside 0 to 9999.
            if !(0..=9999).contains(&time.year()) {
                return Err(Issue::Failed);
            }
            line.push('"');
            line.push_str(&time.rfc3339());
            line.push('"');
            return Ok(());
        }
        Value::Bytes(bytes) if BINARY.contains(&type_name) => {
            use base64::Engine;
            line.push_str("{\"$binary\":\"");
            line.push_str(&base64::engine::general_purpose::STANDARD.encode(bytes));
            line.push_str("\"}");
            return Ok(());
        }
        Value::Text(text) => text.as_bytes(),
        Value::Chars(bytes) | Value::Bytes(bytes) => bytes,
    };
    let text = go_lossy(bytes);
    if exact_number(type_name) {
        if text.is_empty() || !crate::data::json_number(&text) {
            return Err(Issue::Failed);
        }
        line.push_str(&text);
    } else {
        line.push_str(&crate::json::go_encode(&text).map_err(|_| Issue::Failed)?);
    }
    Ok(())
}

/// `streamCSV` and `streamJSONLWithOptions` with the export guard: the result must be the approved names and the
/// sentinel, and a row whose sentinel is true fails the export.
async fn stream(conn: &mut tds::Conn, built: &crate::sqlserver_select::Built, format: Format, frames: &mut Frames) -> Result<u32, crate::sqlserver::Failure> {
    let arguments: Vec<(&str, tds::Param<'_>)> = built.arguments.iter().map(|(name, value)| (name.as_str(), value.param())).collect();
    conn.query(&built.statement, &arguments).await?;
    let names = &built.names;
    let mut types: Vec<String> = Vec::new();
    let mut keys: Vec<String> = Vec::new();
    let mut started = false;
    let mut finished = false;
    let mut count = 0;
    while let Some(token) = conn.next().await? {
        match token {
            Token::Columns(columns) if !started => {
                let shape = columns.len() == names.len() + 1
                    && columns.last().is_some_and(|column| column.name == SENTINEL)
                    && columns.iter().zip(names).all(|(column, name)| column.name == *name);
                if !shape || names.is_empty() || names.len() > export::MAX_FIELDS {
                    return Err(Issue::Failed.into());
                }
                types = columns.iter().map(|column| column.info.database_type_name().to_uppercase()).collect();
                match format {
                    Format::Csv => {
                        let mut header = Vec::with_capacity(names.len());
                        for name in names {
                            if name.contains('\0') {
                                return Err(Issue::Failed.into());
                            }
                            header.push(if export::formula(name) { format!("'{name}") } else { name.clone() });
                        }
                        frames.push(&export::csv_record(&header))?;
                    }
                    Format::Jsonl => {
                        for (index, name) in names.iter().enumerate() {
                            if names[..index].contains(name) {
                                return Err(Issue::Failed.into());
                            }
                            keys.push(format!("{}:", crate::json::go_encode(name).map_err(|_| Issue::Failed)?));
                        }
                    }
                }
                started = true;
            }
            Token::Columns(_) => finished = true,
            Token::Row(values) if started && !finished => {
                if count == export::MAX_ROWS {
                    return Err(Issue::Failed.into());
                }
                // "A SQL Server export row exceeds its value size limits."
                if values.len() != names.len() + 1 || values.last() != Some(&Value::Bool(false)) {
                    return Err(Issue::Failed.into());
                }
                match format {
                    Format::Csv => {
                        let mut cells = Vec::with_capacity(names.len());
                        for (value, type_name) in values.iter().zip(&types).take(names.len()) {
                            cells.push(csv_cell(value, type_name)?);
                        }
                        frames.push(&export::csv_record(&cells))?;
                    }
                    Format::Jsonl => {
                        let mut line = String::from("{");
                        for (index, (value, type_name)) in values.iter().zip(&types).take(names.len()).enumerate() {
                            if index > 0 {
                                line.push(',');
                            }
                            line.push_str(&keys[index]);
                            json_value(&mut line, value, type_name)?;
                        }
                        line.push_str("}\n");
                        frames.push(line.as_bytes())?;
                    }
                }
                count += 1;
                frames.flush(false).await?;
            }
            _ => {}
        }
    }
    if !started {
        return Err(Issue::Failed.into());
    }
    Ok(count)
}

/// The export of a SQL Server SELECT or table (`runSQLServerNativeExport`).
pub(crate) async fn run(source: &Source, format: Format, rows: Rows<'_>) -> Result<(), Exit> {
    let (plan, browse) = match rows {
        Rows::Query { sql, parameters } => {
            if !export::sql_size_valid(sql) {
                return Err(Exit::Failure);
            }
            match prepare(sql, parameters) {
                Ok(Prepared::Ready(plan)) => (*plan, None),
                _ => return Err(Exit::Failure),
            }
        }
        Rows::Relation { object, browse } => {
            if !crate::sqlserver::valid_relation(object, false) {
                return Err(Exit::Failure);
            }
            // A table without settings keeps the browser's whole primary key order.
            let browse = match browse {
                Some(browse) => ExportBrowse::from_browse(browse).ok_or(Exit::Failure)?,
                None => ExportBrowse::default(),
            };
            (Select::star(&object.schema, &object.name), Some(browse))
        }
    };
    let operation = match format {
        Format::Csv => "native-export-csv",
        Format::Jsonl => "native-export-jsonl",
    };
    let mut frames = Frames::default();
    let count = crate::sqlserver::export_session(source, operation, &plan, async |conn, columns| {
        let built = build_export(&plan, columns, browse.as_ref())?;
        stream(conn, &built, format, &mut frames).await
    })
    .await
    .map_err(|_| Exit::Failure)?;
    Ok(frames.finish(count).await?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_encode_as_the_go_export_writes_them() {
        assert_eq!(csv_cell(&Value::Bytes(vec![0xde, 0xad]), "VARBINARY").unwrap(), "\\Bdead");
        assert_eq!(csv_cell(&Value::Bytes(b"-12.50".to_vec()), "DECIMAL").unwrap(), "-12.50");
        assert_eq!(csv_cell(&Value::Text("=1+1".into()), "NVARCHAR").unwrap(), "'=1+1");
        assert_eq!(csv_cell(&Value::Text(String::new()), "NVARCHAR").unwrap(), "\\E");
        let mut line = String::new();
        json_value(&mut line, &Value::Bytes(b"12.5000".to_vec()), "DECIMAL").unwrap();
        json_value(&mut line, &Value::Chars(vec![b'a', 0xff, b'<']), "VARCHAR").unwrap();
        assert_eq!(line, "12.5000\"a\u{fffd}\\u003c\"");
    }
}
