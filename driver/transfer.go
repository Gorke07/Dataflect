package main

import (
	"context"
	"crypto/rand"
	"crypto/sha256"
	"database/sql"
	"encoding/csv"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"time"
	"unicode/utf8"
)

const (
	transferMaxBytes  = 128 << 20
	transferMaxRows   = 100_000
	transferMaxFields = 512
	csvNull           = "\\N"
	csvEmpty          = "\\E"
	csvQuoted         = "\\Q"
)

type transferRequest struct {
	Path           string   `json:"path"`
	ReviewedDigest string   `json:"reviewed_digest,omitempty"`
	Columns        []string `json:"columns,omitempty"`
}

type transferResult struct {
	Rows    int      `json:"rows"`
	Fields  []string `json:"fields,omitempty"`
	Digest  string   `json:"digest,omitempty"`
	Preview *grid    `json:"preview,omitempty"`
}

var errExportPathExists = errors.New("A file already exists at the export path. Choose another name.")

type exportFormat uint8

const (
	exportCSV exportFormat = iota
	exportJSONL
	exportSpreadsheetCSV
)

func formatForExport(operation string) exportFormat {
	if operation == nativeExportCSV {
		return exportSpreadsheetCSV
	}
	if strings.HasSuffix(operation, "-jsonl") {
		return exportJSONL
	}
	return exportCSV
}

func (format exportFormat) label() string {
	if format == exportJSONL {
		return "JSON Lines export"
	}
	return "CSV"
}

func (format exportFormat) outputPath(path string) (string, error) {
	if format == exportJSONL {
		return workspaceOutputPath(path, ".jsonl")
	}
	return transferPath(path)
}

func transferPath(text string) (string, error) {
	return workspaceOutputPath(text, ".csv")
}

func workspaceOutputPath(text, ext string) (string, error) {
	normalized := filepath.FromSlash(text)
	if !filepath.IsLocal(normalized) || !strings.HasSuffix(filepath.Base(normalized), ext) || filepath.Clean(normalized) != normalized {
		return "", fmt.Errorf("Enter a workspace-relative path ending in %s.", ext)
	}
	for _, part := range strings.Split(filepath.ToSlash(text), "/") {
		if part == "." || part == ".." || strings.HasPrefix(part, ".") {
			return "", errors.New("Export paths cannot use hidden directories or parent traversal.")
		}
	}
	return text, nil
}

func exportObject(ctx context.Context, db *sql.DB, req request) (*transferResult, error) {
	projected := req.Operation == "export-visible-csv" || req.Operation == "export-visible-jsonl"
	if !projected && len(req.Transfer.Columns) != 0 {
		return nil, errors.New("Use visible-column export to select columns.")
	}
	format := formatForExport(req.Operation)
	path, err := format.outputPath(req.Transfer.Path)
	if err != nil {
		return nil, err
	}
	tx, err := db.BeginTx(ctx, &sql.TxOptions{ReadOnly: true})
	if err != nil {
		return nil, err
	}
	defer tx.Rollback()
	engine := req.Source.Engine
	query := "SELECT * FROM " + qualified(engine, req.Object)
	var args []any
	if projected {
		if err := verifyVisibleExportColumns(ctx, tx, req); err != nil {
			return nil, err
		}
		query, args, err = dataQuery(ctx, tx, req, req.Transfer.Columns)
	} else if req.Operation == "export-matching-csv" || req.Operation == "export-matching-jsonl" {
		query, args, err = dataQuery(ctx, tx, req, nil)
	}
	if err != nil {
		return nil, err
	}
	query += " LIMIT " + strconv.Itoa(transferMaxRows+1)
	return publishRows(ctx, path, engine, format, func(ctx context.Context) (*sql.Rows, error) {
		return tx.QueryContext(ctx, query, args...)
	}, tx.Rollback)
}

func verifyVisibleExportColumns(ctx context.Context, tx *sql.Tx, req request) error {
	requested := req.Transfer.Columns
	if len(requested) == 0 || len(requested) > columnLimit {
		return fmt.Errorf("Choose 1 to %d visible columns to export.", columnLimit)
	}
	seen := make(map[string]bool, len(requested))
	for _, name := range requested {
		if seen[name] {
			return errors.New("Choose each visible column only once.")
		}
		seen[name] = true
	}
	engine := req.Source.Engine
	if err := requireVisibleCatalogObject(ctx, tx, engine, req.Object); err != nil {
		return err
	}
	headers, err := inspectExportProjection(ctx, tx, engine, req.Object)
	if err != nil {
		return err
	}
	available := make(map[string]int)
	for _, name := range headers[:min(len(headers), columnLimit)] {
		available[name]++
	}
	for _, name := range requested {
		if available[name] != 1 {
			return errors.New("A requested column is no longer visible in the table preview. Refresh the table and choose columns again.")
		}
	}
	return nil
}

// Lock and verify the SELECT * projection before using catalog column metadata.
func inspectExportProjection(ctx context.Context, tx *sql.Tx, engine string, item object) ([]string, error) {
	// The grid comes from SELECT *, which can differ from the column catalog
	// (for example, invisible columns in MySQL or hidden virtual columns).
	rows, err := tx.QueryContext(ctx, "SELECT * FROM "+qualified(engine, item)+" LIMIT 0")
	if err != nil {
		return nil, err
	}
	headers, err := rows.Columns()
	closeErr := rows.Close()
	if err != nil || closeErr != nil {
		return nil, errors.Join(err, closeErr)
	}
	// The projection query acquires the relation's read lock. Check the exact
	// identity again so a replacement between the first check and query
	// cannot silently turn a table export into a view export or vice versa.
	if engine != "sqlite" {
		err = requireVisibleCatalogObject(ctx, tx, engine, item)
		if err != nil {
			return nil, err
		}
	}
	return headers, nil
}

func publishRows(ctx context.Context, path, engine string, format exportFormat, load func(context.Context) (*sql.Rows, error), finish func() error) (*transferResult, error) {
	var count int
	err := publishExport(ctx, path, func(file *os.File) error {
		var err error
		count, err = streamExportRows(ctx, file, engine, format, load)
		if err == nil && finish != nil {
			return finish()
		}
		return err
	})
	if err != nil {
		return nil, err
	}
	return &transferResult{Rows: count}, nil
}

func publishExport(ctx context.Context, path string, write func(*os.File) error) error {
	root, err := os.OpenRoot(".")
	if err != nil {
		return err
	}
	defer root.Close()
	if _, err := root.Lstat(path); err == nil {
		return errExportPathExists
	} else if !errors.Is(err, os.ErrNotExist) {
		return err
	}

	pending := filepath.Join(filepath.Dir(path), ".dataflect-export-"+rand.Text())
	file, err := root.OpenFile(pending, os.O_WRONLY|os.O_CREATE|os.O_EXCL, 0600)
	if err != nil {
		return err
	}
	defer root.Remove(pending)
	defer file.Close()

	if err := write(file); err != nil {
		return err
	}
	if err := file.Sync(); err != nil {
		return err
	}
	if err := file.Close(); err != nil {
		return err
	}
	if err := ctx.Err(); err != nil {
		return err
	}
	// Link only after a complete export, with an atomic no-overwrite destination check.
	if err := root.Link(pending, path); err != nil {
		if errors.Is(err, os.ErrExist) {
			return errExportPathExists
		}
		return err
	}
	return nil
}

func streamExportRows(ctx context.Context, output io.Writer, engine string, format exportFormat, load func(context.Context) (*sql.Rows, error)) (int, error) {
	return streamExportRowsWithOptions(ctx, output, engine, format, exportStreamOptions{}, load)
}

type exportStreamOptions struct {
	guard     *sqlServerExportGuard
	mysqlTime *mysqlExportTime
}

func (options exportStreamOptions) value(engine, dbType string, item any) (any, error) {
	if options.mysqlTime != nil && strings.EqualFold(dbType, "TIMESTAMP") {
		return options.mysqlTime.timestamp(item)
	}
	return transferDateTimeValue(engine, dbType, item), nil
}

func streamExportRowsWithOptions(ctx context.Context, output io.Writer, engine string, format exportFormat, options exportStreamOptions, load func(context.Context) (*sql.Rows, error)) (int, error) {
	if format == exportJSONL {
		return streamJSONLWithOptions(ctx, output, engine, options, load)
	}
	return streamCSV(ctx, output, engine, format == exportSpreadsheetCSV, options, load)
}

func streamCSV(ctx context.Context, output io.Writer, engine string, spreadsheetSafe bool, options exportStreamOptions, load func(context.Context) (*sql.Rows, error)) (int, error) {
	guard := options.guard
	rowContext, cancel := context.WithCancel(ctx)
	rows, err := load(rowContext)
	if err != nil {
		cancel()
		return 0, err
	}
	// Cancel before closing on an early exit, so a server need not send
	// the entire remaining result after the row or byte limit is reached.
	defer rows.Close()
	defer cancel()
	names, err := rows.Columns()
	if err != nil {
		return 0, err
	}
	fieldCount := len(names)
	if guard != nil {
		names, err = guard.resultNames(names)
		if err != nil {
			return 0, err
		}
	}
	if len(names) == 0 || len(names) > transferMaxFields {
		return 0, errors.New("CSV export requires a result with 1 to 512 fields.")
	}
	types, err := rows.ColumnTypes()
	if err != nil {
		return 0, err
	}

	bounded := &transferWriter{output: output}
	writer := csv.NewWriter(bounded)
	if spreadsheetSafe {
		for i, name := range names {
			if !utf8.ValidString(name) || strings.ContainsRune(name, 0) {
				return 0, errors.New("CSV supports UTF-8 column names without NUL bytes.")
			}
			if csvNeedsFormulaEscape(name) {
				names[i] = "'" + name
			}
		}
	}
	if err := writer.Write(names); err != nil {
		return 0, err
	}
	values, pointers := make([]any, fieldCount), make([]any, fieldCount)
	encoded := make([]string, len(names))
	for i := range values {
		pointers[i] = &values[i]
	}
	count := 0
	for rows.Next() {
		if count == transferMaxRows {
			return 0, errors.New("The result exceeds the 100,000-row CSV transfer limit.")
		}
		if err := rows.Scan(pointers...); err != nil {
			return 0, err
		}
		if guard != nil {
			if err := guard.verifyRow(values); err != nil {
				return 0, err
			}
		}
		for i, item := range values[:len(names)] {
			typeName := types[i].DatabaseTypeName()
			if _, binary := item.([]byte); engine == "sqlite" && binary {
				typeName = "BLOB"
			}
			if data, binary := item.([]byte); guard != nil && binary && jsonlBinaryType(engine, strings.ToUpper(typeName)) {
				encoded[i] = "\\B" + hex.EncodeToString(data)
				continue
			}
			cell, err := options.value(engine, typeName, item)
			if err == nil {
				encoded[i], err = encodeCSVCell(cell, typeName)
			}
			if err == nil && spreadsheetSafe {
				encoded[i], err = protectExportCSVCell(item, typeName, encoded[i])
			}
			if err != nil {
				return 0, fmt.Errorf("row %d, column %q: %w", count+1, names[i], err)
			}
		}
		if err := writer.Write(encoded); err != nil {
			return 0, err
		}
		count++
	}
	if err := rows.Err(); err != nil {
		return 0, err
	}
	if err := rows.Close(); err != nil {
		return 0, err
	}
	writer.Flush()
	if err := writer.Error(); err != nil {
		return 0, err
	}
	return count, nil
}

type transferWriter struct {
	output  io.Writer
	written int
	format  exportFormat
}

func transferDateTimeValue(engine, dbType string, item any) any {
	value, ok := item.(time.Time)
	if !ok || engine != "postgres" || value.Year() < 1 || value.Year() > 9999 {
		return item
	}
	switch strings.ToUpper(dbType) {
	case "DATE":
		return value.Format(time.DateOnly)
	case "TIMESTAMP":
		return value.Format("2006-01-02T15:04:05.999999999")
	default:
		return item
	}
}

func (w *transferWriter) Write(bytes []byte) (int, error) {
	if len(bytes) > transferMaxBytes-w.written {
		return 0, fmt.Errorf("The %s exceeds the 128 MiB transfer limit.", w.format.label())
	}
	n, err := w.output.Write(bytes)
	w.written += n
	return n, err
}

func encodeCSVCell(item any, dbType string) (string, error) {
	var encoded string
	switch value := item.(type) {
	case nil:
		return csvNull, nil
	case []byte:
		switch strings.ToUpper(dbType) {
		case "BYTEA", "BINARY", "VARBINARY", "BLOB", "MEDIUMBLOB", "LONGBLOB", "TINYBLOB", "BIT":
			return "", errors.New("binary values require a native database backup")
		}
		encoded = string(value)
	case time.Time:
		encoded = value.Format(time.RFC3339Nano)
	default:
		encoded = fmt.Sprint(value)
	}
	if !utf8.ValidString(encoded) || strings.ContainsRune(encoded, 0) {
		return "", errors.New("CSV supports UTF-8 text without NUL bytes")
	}
	if encoded == "" {
		return csvEmpty, nil
	}
	if strings.ContainsRune(encoded, '\r') {
		return csvQuoted + strconv.Quote(encoded), nil
	}
	if strings.HasPrefix(encoded, "\\") {
		encoded = "\\" + encoded
	}
	return encoded, nil
}

func decodeCSVCell(text string) (any, error) {
	if !utf8.ValidString(text) || strings.ContainsRune(text, 0) {
		return nil, errors.New("the CSV contains invalid UTF-8 or NUL bytes")
	}
	if text == csvNull {
		return nil, nil
	}
	if text == csvEmpty {
		return "", nil
	}
	if strings.HasPrefix(text, csvQuoted) {
		decoded, err := strconv.Unquote(text[len(csvQuoted):])
		if err != nil || !utf8.ValidString(decoded) || strings.ContainsRune(decoded, 0) {
			return nil, errors.New("invalid escaped CSV value")
		}
		return decoded, nil
	}
	if strings.HasPrefix(text, "\\\\") {
		return text[1:], nil
	}
	return text, nil
}

func runImport(ctx context.Context, db *sql.DB, req request) (*transferResult, error) {
	format := formatForExport(req.Operation)
	read := readCSVImport
	if format == exportJSONL {
		read = readJSONLImport
	}
	if req.Object.Kind != "table" {
		return nil, errors.New("Imports require a table.")
	}
	apply := req.Operation == "import-csv" || req.Operation == "import-jsonl"
	if !apply {
		if err := requireVisibleCatalogObject(ctx, db, req.Source.Engine, req.Object); err != nil {
			return nil, err
		}
		return read(ctx, db, req, nil)
	}
	if len(req.Transfer.ReviewedDigest) != sha256.Size*2 {
		return nil, errors.New("Preview the file before importing.")
	}
	tx, err := db.BeginTx(ctx, nil)
	if err != nil {
		return nil, err
	}
	defer tx.Rollback()
	if req.Source.Engine == "postgres" {
		if _, err := tx.ExecContext(ctx, "LOCK TABLE "+qualified(req.Source.Engine, req.Object)+" IN ROW EXCLUSIVE MODE"); err != nil {
			return nil, err
		}
	}
	if req.Source.Engine == "mysql" {
		var unused int
		if err := tx.QueryRowContext(ctx, "SELECT 1 FROM "+qualified(req.Source.Engine, req.Object)+" LIMIT 0").Scan(&unused); err != sql.ErrNoRows {
			return nil, err
		}
		var engine string
		err := tx.QueryRowContext(ctx, `SELECT ENGINE FROM INFORMATION_SCHEMA.TABLES WHERE TABLE_SCHEMA=? AND TABLE_NAME=?
			AND BINARY TABLE_SCHEMA=BINARY ? AND BINARY TABLE_NAME=BINARY ?`, req.Object.Schema, req.Object.Name, req.Object.Schema, req.Object.Name).Scan(&engine)
		if err != nil {
			return nil, err
		}
		if engine != "InnoDB" {
			return nil, errors.New("Imports require an InnoDB target table.")
		}
		if format == exportJSONL {
			if _, err := tx.ExecContext(ctx, `SET SESSION sql_mode = CONCAT_WS(',',NULLIF(@@session.sql_mode,''),'STRICT_ALL_TABLES')`); err != nil {
				return nil, err
			}
		} else if err := enableStrictMySQLWrites(ctx, tx); err != nil {
			return nil, err
		}
	}
	if err := requireVisibleCatalogObject(ctx, tx, req.Source.Engine, req.Object); err != nil {
		return nil, err
	}
	result, err := read(ctx, tx, req, tx)
	if err != nil {
		return nil, err
	}
	if err := enforceDatabaseWritePolicy(req); err != nil {
		return nil, err
	}
	if err := tx.Commit(); err != nil {
		return nil, &changeCommitError{cause: err}
	}
	return result, nil
}

func openImportFile(path, format string) (*os.File, error) {
	root, err := os.OpenRoot(".")
	if err != nil {
		return nil, err
	}
	defer root.Close()
	info, err := root.Lstat(path)
	if err != nil {
		return nil, err
	}
	if !info.Mode().IsRegular() || info.Size() > transferMaxBytes {
		return nil, fmt.Errorf("Choose a regular %s file up to 128 MiB.", format)
	}
	file, err := root.Open(path)
	if err != nil {
		return nil, err
	}
	opened, err := file.Stat()
	if err != nil {
		file.Close()
		return nil, err
	}
	if !os.SameFile(info, opened) {
		file.Close()
		return nil, fmt.Errorf("The %s file changed while it was opened.", format)
	}
	return file, nil
}

func readCSVImport(ctx context.Context, db queryer, req request, tx *sql.Tx) (*transferResult, error) {
	path, err := transferPath(req.Transfer.Path)
	if err != nil {
		return nil, err
	}
	file, err := openImportFile(path, "CSV")
	if err != nil {
		return nil, err
	}
	defer file.Close()

	digest := sha256.New()
	limit := &io.LimitedReader{R: file, N: transferMaxBytes + 1}
	reader := csv.NewReader(io.TeeReader(limit, digest))
	reader.ReuseRecord = true
	header, err := reader.Read()
	if err != nil {
		return nil, fmt.Errorf("CSV header: %w", err)
	}
	if len(header) == 0 || len(header) > transferMaxFields {
		return nil, errors.New("The CSV requires 1–512 header fields.")
	}
	header = append([]string(nil), header...)
	header[0] = strings.TrimPrefix(header[0], "\uFEFF")

	columns, err := listColumns(ctx, db, req.Source.Engine, req.Object)
	if err != nil {
		return nil, err
	}
	fields, err := resolveCSVColumns(columns, header)
	if err != nil {
		return nil, err
	}
	metadata, err := json.Marshal(columns)
	if err != nil {
		return nil, err
	}

	var insert *sql.Stmt
	if tx != nil {
		if err := enforceDatabaseWritePolicy(req); err != nil {
			return nil, err
		}
		insert, err = tx.PrepareContext(ctx, csvInsertSQL(req.Source.Engine, req.Object, fields))
		if err != nil {
			return nil, err
		}
		defer insert.Close()
	}
	result := &transferResult{Fields: header}
	if tx == nil {
		result.Preview = &grid{Columns: header[:min(20, len(header))], Rows: [][]value{}, HiddenColumns: max(0, len(header)-20)}
	}
	args := make([]any, len(fields))
	for {
		if err := ctx.Err(); err != nil {
			return nil, err
		}
		record, err := reader.Read()
		if errors.Is(err, io.EOF) {
			break
		}
		if err != nil {
			return nil, fmt.Errorf("CSV data row %d: %w", result.Rows+1, err)
		}
		if result.Rows >= transferMaxRows {
			return nil, errors.New("The file exceeds the 100,000-row CSV transfer limit.")
		}
		for index, text := range record {
			args[index], err = decodeCSVCell(text)
			if err != nil {
				return nil, fmt.Errorf("CSV data row %d: %w", result.Rows+1, err)
			}
			if args[index] == nil && fields[index].Nullable == "No" {
				return nil, fmt.Errorf("CSV data row %d has NULL for required column %q", result.Rows+1, fields[index].Name)
			}
		}
		if insert != nil {
			if _, err := insert.ExecContext(ctx, args...); err != nil {
				return nil, fmt.Errorf("import failed on data row %d: %w", result.Rows+1, err)
			}
			if req.Source.Engine == "mysql" {
				warned, err := mysqlWriteWarned(ctx, tx)
				if err != nil {
					return nil, err
				}
				if warned {
					return nil, fmt.Errorf("MySQL reported a warning on CSV data row %d. No rows were imported.", result.Rows+1)
				}
			}
		} else if result.Rows < 20 {
			cells := make([]value, len(result.Preview.Columns))
			for i := range cells {
				cells[i] = formatValue(args[i], "")
			}
			result.Preview.Rows = append(result.Preview.Rows, cells)
		}
		result.Rows++
	}
	if limit.N <= 0 {
		return nil, errors.New("The CSV exceeds the 128 MiB transfer limit.")
	}
	if result.Rows == 0 {
		return nil, errors.New("The CSV contains no data rows.")
	}
	if result.Preview != nil {
		result.Preview.MoreRows = result.Rows > len(result.Preview.Rows)
	}
	_, _ = digest.Write(metadata)
	result.Digest = hex.EncodeToString(digest.Sum(nil))
	if tx != nil && result.Digest != req.Transfer.ReviewedDigest {
		return nil, errors.New("The CSV file or destination schema changed after review. No rows were imported.")
	}
	return result, nil
}

func resolveCSVColumns(columns []column, header []string) ([]column, error) {
	known := make(map[string]column, len(columns))
	for _, field := range columns {
		known[field.Name] = field
	}
	fields := make([]column, 0, len(header))
	seen := make(map[string]bool, len(header))
	for _, name := range header {
		field, exists := known[name]
		if !exists || field.Generated || seen[name] {
			return nil, fmt.Errorf("CSV column %q is missing, generated, or repeated", name)
		}
		seen[name] = true
		fields = append(fields, field)
	}
	for _, field := range columns {
		if !seen[field.Name] && !field.Generated && field.Nullable == "No" && !field.Default.Valid && field.Primary == 0 {
			return nil, fmt.Errorf("the CSV is missing required column %q", field.Name)
		}
	}
	return fields, nil
}

func csvInsertSQL(engine string, item object, fields []column) string {
	names, params := make([]string, len(fields)), make([]string, len(fields))
	for i, field := range fields {
		names[i] = quote(engine, field.Name)
		params[i] = "?"
		if engine == "postgres" {
			params[i] = fmt.Sprintf("CAST($%d::text AS %s)", i+1, field.ComparisonType)
		}
	}
	return "INSERT INTO " + qualified(engine, item) + " (" + strings.Join(names, ", ") + ") VALUES (" + strings.Join(params, ", ") + ")"
}
