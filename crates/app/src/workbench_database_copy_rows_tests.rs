use super::*;

fn preview(columns: &[&str], rows: Vec<Vec<Cell>>) -> Preview {
    Preview { columns: columns.iter().map(|name| (*name).to_owned()).collect(), rows, more_rows: true, hidden_columns: 1 }
}

fn text(value: &str) -> Cell {
    Cell::Text { value: value.into(), complete: true }
}

fn all(preview: &Preview) -> (Vec<usize>, Vec<usize>) {
    ((0..preview.columns.len()).collect(), (0..preview.rows.len()).collect())
}

fn copy_all(preview: &Preview, format: Format, dialect: SqlDialect) -> Result<Copied, Incomplete> {
    let (columns, rows) = all(preview);
    copy(&Rows { preview, exact: None, columns: &columns, rows: &rows }, format, &SqlTarget { dialect, relation: Some((None, "items")) })
}

fn text_of(preview: &Preview, format: Format) -> String {
    copy_all(preview, format, SqlDialect::Sqlite).unwrap().text
}

#[test]
fn csv_keeps_null_apart_from_empty_text_and_counts_clipped_values() {
    let input = preview(
        &["nullable", "blank", "not,e", "preview", "blob", "number"],
        vec![vec![
            Cell::Null,
            text(""),
            text("a,\"b\"\r\nc\0"),
            Cell::Text { value: "partial".into(), complete: false },
            Cell::Blob { prefix: vec![0, 255], length: 3 },
            Cell::Integer(-7),
            text("not displayed"),
        ]],
    );
    let copied = copy_all(&input, Format::Csv, SqlDialect::Sqlite).unwrap();
    assert_eq!(copied.text, "\"nullable\",\"blank\",\"not,e\",\"preview\",\"blob\",\"number\"\r\n,\"\",\"a,\"\"b\"\"\r\nc␀\",\"partial…\",\"0x00ff…\",\"-7\"");
    assert_eq!((copied.rows, copied.clipped), (1, 2));
}

#[test]
fn csv_protects_untrusted_headers_and_string_values_from_formula_interpretation() {
    let input = preview(
        &["=column", "padded", "international", "numeric text", "real"],
        vec![vec![text("\t =1+1"), text("\u{feff}@SUM(1)"), text("＋1"), text("-5"), Cell::Real(-0.5)]],
    );
    assert_eq!(
        text_of(&input, Format::Csv),
        "\"'=column\",\"padded\",\"international\",\"numeric text\",\"real\"\r\n\"'\t =1+1\",\"'\u{feff}@SUM(1)\",\"'＋1\",\"'-5\",\"-0.5\""
    );
}

#[test]
fn csv_uses_exact_values_retained_beside_a_clipped_preview() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let long = "x".repeat(1_000);
    let connection = rusqlite::Connection::open(file.path()).unwrap();
    connection.execute_batch("CREATE TABLE t (v TEXT);").unwrap();
    connection.execute("INSERT INTO t VALUES (?1)", [&long]).unwrap();
    let snapshot = database::sqlite_inspectable_preview_cancellable(file.path(), "SELECT v FROM t", &database::QueryCancellation::default()).unwrap();
    assert!(matches!(snapshot.preview.rows[0][0], Cell::Text { complete: false, .. }));
    let copied = copy(
        &Rows { preview: &snapshot.preview, exact: Some(&snapshot), columns: &[0], rows: &[0] },
        Format::Csv,
        &SqlTarget { dialect: SqlDialect::Sqlite, relation: None },
    )
    .unwrap();
    assert_eq!(copied.text, format!("\"v\"\r\n\"{long}\""));
    assert_eq!(copied.clipped, 0);
}

#[test]
fn tsv_copies_rows_without_headers_and_quotes_only_when_needed() {
    let input =
        preview(&["id", "note"], vec![vec![Cell::Integer(1), text("plain")], vec![Cell::Null, text("tab\there \"q\"")], vec![Cell::Real(2.5), text("=1+1")]]);
    assert_eq!(text_of(&input, Format::Tsv), "1\tplain\n\t\"tab\there \"\"q\"\"\"\n2.5\t'=1+1");
    assert_eq!(text_of(&input, Format::TsvWithHeaders), "id\tnote\n1\tplain\n\t\"tab\there \"\"q\"\"\"\n2.5\t'=1+1");
}

#[test]
fn copies_only_the_chosen_rows_and_columns_in_grid_order() {
    let input =
        preview(&["a", "b", "c"], vec![vec![Cell::Integer(1), Cell::Integer(2), Cell::Integer(3)], vec![Cell::Integer(4), Cell::Integer(5), Cell::Integer(6)]]);
    let copied = copy(
        &Rows { preview: &input, exact: None, columns: &[2, 0], rows: &[1] },
        Format::TsvWithHeaders,
        &SqlTarget { dialect: SqlDialect::Sqlite, relation: None },
    )
    .unwrap();
    assert_eq!(copied.text, "c\ta\n6\t4");
    assert_eq!(copied.rows, 1);
}

#[test]
fn json_keeps_types_and_disambiguates_repeated_column_names() {
    let input = preview(
        &["id", "id", "name", "ratio", "raw", "missing"],
        vec![vec![Cell::Integer(7), Cell::Integer(8), text("Ada \"L\""), Cell::Real(f64::INFINITY), Cell::Blob { prefix: vec![1, 2], length: 2 }, Cell::Null]],
    );
    let value: serde_json::Value = serde_json::from_str(&text_of(&input, Format::Json)).unwrap();
    assert_eq!(value, serde_json::json!([{ "id": 7, "id_2": 8, "name": "Ada \"L\"", "ratio": "inf", "raw": "0x0102", "missing": null }]));
}

#[test]
fn json_and_sql_refuse_partly_loaded_values() {
    let input = preview(&["v"], vec![vec![Cell::Text { value: "cut".into(), complete: false }], vec![Cell::Blob { prefix: vec![1], length: 9 }]]);
    assert_eq!(copy_all(&input, Format::Json, SqlDialect::Sqlite), Err(Incomplete(2)));
    assert_eq!(copy_all(&input, Format::SqlInsert, SqlDialect::Postgres), Err(Incomplete(2)));
    assert_eq!(copy_all(&input, Format::Markdown, SqlDialect::Sqlite).unwrap().clipped, 2);
}

#[test]
fn markdown_escapes_pipes_and_line_breaks() {
    let input = preview(&["a|b", "c"], vec![vec![text("x|y\nz"), Cell::Null]]);
    assert_eq!(text_of(&input, Format::Markdown), "| a\\|b | c |\n| --- | --- |\n| x\\|y<br>z | NULL |");
}

#[test]
fn sql_inserts_quote_identifiers_and_values_for_each_engine() {
    let input = preview(
        &["id", "na\"me", "raw", "ratio"],
        vec![vec![Cell::Integer(1), text("O'Brien \\ ok"), Cell::Blob { prefix: vec![0xab], length: 1 }, Cell::Real(3.0)]],
    );
    let insert = |dialect, relation| {
        let (columns, rows) = all(&input);
        copy(&Rows { preview: &input, exact: None, columns: &columns, rows: &rows }, Format::SqlInsert, &SqlTarget { dialect, relation }).unwrap().text
    };
    assert_eq!(
        insert(SqlDialect::Sqlite, Some((None, "my table"))),
        "INSERT INTO \"my table\" (\"id\", \"na\"\"me\", \"raw\", \"ratio\") VALUES (1, 'O''Brien \\ ok', X'ab', 3.0);"
    );
    assert_eq!(
        insert(SqlDialect::Postgres, Some((Some("public"), "t"))),
        "INSERT INTO \"public\".\"t\" (\"id\", \"na\"\"me\", \"raw\", \"ratio\") VALUES (1, 'O''Brien \\ ok', '\\xab'::bytea, 3.0);"
    );
    assert_eq!(insert(SqlDialect::Mysql, Some((None, "t"))), "INSERT INTO `t` (`id`, `na\"me`, `raw`, `ratio`) VALUES (1, 'O''Brien \\\\ ok', X'ab', 3.0);");
    assert_eq!(
        insert(SqlDialect::SqlServer, Some((Some("dbo"), "t]x"))),
        "INSERT INTO [dbo].[t]]x] ([id], [na\"me], [raw], [ratio]) VALUES (1, N'O''Brien \\ ok', 0xab, 3.0);"
    );
    assert!(insert(SqlDialect::Sqlite, None).starts_with("INSERT INTO \"table_name\" "));
}

#[test]
fn sql_inserts_write_null_and_non_finite_reals_the_engine_accepts() {
    let input = preview(&["v"], vec![vec![Cell::Null], vec![Cell::Real(f64::NEG_INFINITY)], vec![Cell::Real(f64::NAN)]]);
    let text = |dialect| copy_all(&input, Format::SqlInsert, dialect).unwrap().text;
    assert_eq!(
        text(SqlDialect::Postgres).lines().map(|line| line.rsplit("VALUES ").next().unwrap()).collect::<Vec<_>>(),
        ["(NULL);", "('-Infinity');", "('NaN');"]
    );
    assert_eq!(text(SqlDialect::Sqlite).lines().nth(1).unwrap(), "INSERT INTO \"items\" (\"v\") VALUES (-9e999);");
    assert!(text(SqlDialect::Mysql).lines().skip(1).all(|line| line.ends_with("VALUES (NULL);")));
}
