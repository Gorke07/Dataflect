package main

import (
	"context"
	"database/sql"
	"encoding/json"
	"errors"
	"fmt"
	"slices"
	"strconv"
	"strings"
	"unicode/utf8"
)

const (
	nativeDataOperation    = "native-data-snapshot"
	nativeDataMaxRows      = 10_000
	nativeDataMaxColumns   = 128
	nativeDataOutputLimit  = 32 << 20
	nativeDataMaxCellBytes = 1 << 20
	nativeDataRawLimit     = 128 << 20
)

type nativeDataSnapshot struct {
	LayoutRevision    string             `json:"layout_revision,omitempty"`
	Columns           []nativeDataColumn `json:"columns"`
	Rows              []nativeDataRow    `json:"rows"`
	DeletionSupported bool               `json:"deletion_supported"`
}

type nativeDataColumn struct {
	Name       string `json:"name"`
	DataType   string `json:"data_type"`
	Kind       string `json:"kind"`
	PrimaryKey int    `json:"primary_key"`
}

type nativeDataRow struct {
	Revision string           `json:"revision,omitempty"`
	Key      []string         `json:"key"`
	Cells    []nativeDataCell `json:"cells"`
}

type nativeDataCell struct {
	Digest  string `json:"digest"`
	Display value  `json:"display"`
}

type nativeDataIssue struct {
	Code string `json:"code"`
}

func (issue *nativeDataIssue) Error() string { return issue.Code }

func nativeDataIssueResponse(code string) response {
	return response{NativeDataIssue: &nativeDataIssue{Code: code}}
}

func executeNativeDataSnapshot(ctx context.Context, req request) response {
	if !req.Source.ReadOnly || (req.Source.Engine != "postgres" && req.Source.Engine != "mysql") || req.Source.Path != "" ||
		req.Object.Kind != "table" || !validBrowseColumnName(req.Object.Schema) || !validBrowseColumnName(req.Object.Name) ||
		req.SQL != "" || req.NativeImport != nil || req.NativeReview != nil || req.Browse != nil ||
		req.Filters != nil || req.Sorts != nil || req.Parameters != nil || req.Page != 0 || req.SchemaName != nil ||
		req.SQLCursor != nil || req.SQLSpan != nil || req.QueryTimeoutSeconds != nil || req.QueryRowLimit != nil ||
		req.Transfer.Path != "" || req.Transfer.ReviewedDigest != "" || len(req.Transfer.Columns) != 0 || len(req.Changes) != 0 {
		return nativeDataIssueResponse("invalid_request")
	}
	ctx, cancel := context.WithTimeout(ctx, operationTimeout(req.Operation))
	defer cancel()
	db, err := connect(req.Source, req.Operation)
	if err != nil {
		return nativeDataIssueResponse("target_unavailable")
	}
	defer db.Close()
	snapshot, err := readNativeDataSnapshot(ctx, db, req)
	if err == nil {
		return response{NativeDataSnapshot: snapshot}
	}
	if ctx.Err() != nil {
		return nativeDataIssueResponse("cancelled")
	}
	var issue *nativeDataIssue
	if errors.As(err, &issue) {
		return response{NativeDataIssue: issue}
	}
	return nativeDataIssueResponse("failed")
}

func readNativeDataSnapshot(ctx context.Context, db *sql.DB, req request) (*nativeDataSnapshot, error) {
	tx, err := db.BeginTx(ctx, &sql.TxOptions{ReadOnly: true, Isolation: sql.LevelRepeatableRead})
	if err != nil {
		return nil, &nativeDataIssue{"target_unavailable"}
	}
	defer tx.Rollback()
	columns, primary, err := nativeDataInventory(ctx, tx, req.Source.Engine, req.Object)
	if err != nil {
		return nil, err
	}
	// Reserve the layout digest's maximum wire size before the row budget
	// is evaluated. The read is useful even if the extra transfer-only
	// catalog proof is unavailable to the account.
	snapshot, err := collectNativeDataRows(ctx, tx, req.Source.Engine, req.Object, columns, primary, strings.Repeat("0", 64))
	if err != nil {
		return nil, err
	}
	snapshot.LayoutRevision, _ = nativeDataLayout(ctx, tx, req.Source, req.Object, columns)
	// Offer reviewed deletions only once the visible target's current
	// metadata can support them. The write path repeats this proof under
	// its target locks because the catalog may change after comparison.
	if snapshot.LayoutRevision != "" && (req.Source.Engine == "postgres" || mysqlDeleteTopologyLockSupported(ctx, tx)) {
		snapshot.DeletionSupported = verifyNativeTransferDelete(ctx, tx, req.Source.Engine, req.Object) == nil
	}
	if snapshot.LayoutRevision == "" {
		for i := range snapshot.Rows {
			snapshot.Rows[i].Revision = ""
		}
	}
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	if err := tx.Rollback(); err != nil {
		return nil, err
	}
	return snapshot, nil
}

func nativeDataInventory(ctx context.Context, tx *sql.Tx, engine string, item object) ([]nativeDataColumn, []int, error) {
	return nativeDataInventoryWithPrimaryOrder(ctx, tx, engine, item, false)
}

func nativeDataInventoryWithPrimaryOrder(ctx context.Context, tx *sql.Tx, engine string, item object, orderedMySQLPrimary bool) ([]nativeDataColumn, []int, error) {
	var columns []column
	var key []string
	var err error
	if engine == "postgres" {
		columns, key, err = postgresNativeDataInventory(ctx, tx, item)
	} else {
		columns, key, err = mysqlNativeDataInventory(ctx, tx, item, orderedMySQLPrimary)
	}
	if err != nil {
		return nil, nil, err
	}
	return nativeDataColumns(engine, columns, key)
}

func postgresNativeDataInventory(ctx context.Context, tx *sql.Tx, item object) ([]column, []string, error) {
	unavailable := &nativeDataIssue{"target_unavailable"}
	// Lock before reading the catalog or relation data. The same
	// repeatable-read transaction supplies the catalog and all values.
	if _, err := tx.ExecContext(ctx, "LOCK TABLE ONLY "+qualified("postgres", item)+" IN ACCESS SHARE MODE"); err != nil {
		return nil, nil, unavailable
	}
	if err := requireVisibleCatalogObject(ctx, tx, "postgres", item); err != nil {
		return nil, nil, unavailable
	}
	for _, setting := range []string{
		"SET LOCAL search_path TO pg_catalog",
		"SET LOCAL DateStyle TO 'ISO, YMD'",
		"SET LOCAL TIME ZONE 'UTC'",
	} {
		if _, err := tx.ExecContext(ctx, setting); err != nil {
			return nil, nil, unavailable
		}
	}
	var eligible bool
	if err := tx.QueryRowContext(ctx, `SELECT c.relkind='r' AND NOT pg_catalog.row_security_active(c.oid) AND NOT EXISTS (
		SELECT 1 FROM pg_catalog.pg_inherits h WHERE h.inhparent=c.oid)
		FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
		WHERE n.nspname=$1 AND c.relname=$2`, item.Schema, item.Name).Scan(&eligible); err != nil || !eligible {
		return nil, nil, unavailable
	}
	fields, err := readNativeDataColumns(ctx, tx, "postgres", item)
	if err != nil {
		return nil, nil, unavailable
	}
	rows, err := tx.QueryContext(ctx, `SELECT a.attname, a.attnotnull
		FROM pg_catalog.pg_index i JOIN pg_catalog.pg_class c ON c.oid=i.indrelid
		JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
		CROSS JOIN LATERAL pg_catalog.unnest(i.indkey) WITH ORDINALITY AS k(attnum, position)
		LEFT JOIN pg_catalog.pg_attribute a ON a.attrelid=c.oid AND a.attnum=k.attnum AND NOT a.attisdropped
		WHERE n.nspname=$1 AND c.relname=$2 AND i.indisprimary AND i.indisvalid AND i.indisready
			AND i.indisunique AND k.position<=i.indnkeyatts
		ORDER BY k.position LIMIT 129`, item.Schema, item.Name)
	if err != nil {
		return nil, nil, unavailable
	}
	defer rows.Close()
	var key []string
	for rows.Next() {
		var name string
		var nonNull bool
		if err := rows.Scan(&name, &nonNull); err != nil || !nonNull {
			return nil, nil, &nativeDataIssue{"unsupported_key"}
		}
		key = append(key, name)
	}
	return fields, key, rows.Err()
}

func mysqlNativeDataInventory(ctx context.Context, tx *sql.Tx, item object, orderedPrimary bool) ([]column, []string, error) {
	unavailable := &nativeDataIssue{"target_unavailable"}
	if err := requireVisibleCatalogObject(ctx, tx, "mysql", item); err != nil {
		return nil, nil, unavailable
	}
	if _, err := inspectExportProjection(ctx, tx, "mysql", item); err != nil {
		return nil, nil, unavailable
	}
	var storage string
	if err := tx.QueryRowContext(ctx, `SELECT ENGINE FROM INFORMATION_SCHEMA.TABLES WHERE `+mysqlCurrentSchema+`
		AND TABLE_SCHEMA=? AND TABLE_NAME=? AND BINARY TABLE_SCHEMA=BINARY ? AND BINARY TABLE_NAME=BINARY ? AND TABLE_TYPE='BASE TABLE'`,
		item.Schema, item.Name, item.Schema, item.Name).Scan(&storage); err != nil || !strings.EqualFold(storage, "InnoDB") {
		return nil, nil, unavailable
	}
	if _, err := tx.ExecContext(ctx, "SET SESSION time_zone='+00:00', character_set_results=utf8mb4"); err != nil {
		return nil, nil, unavailable
	}
	fields, err := readNativeDataColumns(ctx, tx, "mysql", item)
	if err != nil {
		return nil, nil, unavailable
	}
	if len(fields) > nativeDataMaxColumns {
		return nil, nil, &nativeDataIssue{"limit"}
	}
	known := make([]catalogColumn, len(fields))
	for i, field := range fields {
		known[i].Name = field.Name
	}
	if err := verifyMySQLCompareColumns(ctx, tx, item, known); err != nil {
		return nil, nil, unavailable
	}
	key, err := mysqlReadPrimaryKey(ctx, tx, item, orderedPrimary)
	if err != nil {
		return nil, nil, &nativeDataIssue{"unsupported_key"}
	}
	return fields, key, nil
}

func readNativeDataColumns(ctx context.Context, tx *sql.Tx, engine string, item object) ([]column, error) {
	statement := `SELECT a.attname, pg_catalog.left(pg_catalog.format_type(a.atttypid,a.atttypmod),4097),
		pg_catalog.left(pg_catalog.format_type(a.atttypid,-1),4097),
		CASE WHEN a.attnotnull THEN 'NO' ELSE 'YES' END
		FROM pg_catalog.pg_attribute a JOIN pg_catalog.pg_class c ON c.oid=a.attrelid
		JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
		WHERE n.nspname=$1 AND c.relname=$2 AND a.attnum>0 AND NOT a.attisdropped ORDER BY a.attnum LIMIT 129`
	args := []any{item.Schema, item.Name}
	if engine == "mysql" {
		statement = `SELECT COLUMN_NAME,LEFT(COLUMN_TYPE,4097),'',IS_NULLABLE FROM INFORMATION_SCHEMA.COLUMNS
			WHERE TABLE_SCHEMA=? AND TABLE_NAME=? AND BINARY TABLE_SCHEMA=BINARY ? AND BINARY TABLE_NAME=BINARY ?
			ORDER BY ORDINAL_POSITION LIMIT 129`
		args = append(args, item.Schema, item.Name)
	}
	rows, err := tx.QueryContext(ctx, statement, args...)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	fields := make([]column, 0)
	for rows.Next() {
		var field column
		if err := rows.Scan(&field.Name, &field.Type, &field.ComparisonType, &field.Nullable); err != nil {
			return nil, err
		}
		fields = append(fields, field)
	}
	return fields, rows.Err()
}

func nativeDataColumns(engine string, columns []column, key []string) ([]nativeDataColumn, []int, error) {
	if len(columns) > nativeDataMaxColumns {
		return nil, nil, &nativeDataIssue{"limit"}
	}
	if len(key) == 0 || len(key) > len(columns) {
		return nil, nil, &nativeDataIssue{"unsupported_key"}
	}
	result := make([]nativeDataColumn, len(columns))
	ordinals := make(map[string]int, len(key))
	positions := make([]int, len(key))
	for i := range positions {
		positions[i] = -1
		if _, duplicate := ordinals[key[i]]; duplicate {
			return nil, nil, &nativeDataIssue{"unsupported_key"}
		}
		ordinals[key[i]] = i + 1
	}
	seen := make(map[string]bool, len(columns))
	for i, column := range columns {
		if !validBrowseColumnName(column.Name) || column.Type == "" || len(column.Type) > 4096 ||
			!utf8.ValidString(column.Type) || strings.ContainsRune(column.Type, 0) || seen[column.Name] {
			return nil, nil, &nativeDataIssue{"target_unavailable"}
		}
		seen[column.Name] = true
		kind := nativeDataKind(engine, column)
		ordinal := ordinals[column.Name]
		if ordinal != 0 {
			if kind == "" || kind == "float" || kind == "json" || !strings.EqualFold(column.Nullable, "no") {
				return nil, nil, &nativeDataIssue{"unsupported_key"}
			}
			positions[ordinal-1] = i
		}
		if kind == "" {
			return nil, nil, &nativeDataIssue{"unsupported_type"}
		}
		result[i] = nativeDataColumn{column.Name, column.Type, kind, ordinal}
	}
	if slices.Contains(positions, -1) {
		return nil, nil, &nativeDataIssue{"unsupported_key"}
	}
	return result, positions, nil
}

func nativeDataKind(engine string, column column) string {
	base := jsonlSQLType(engine, column)
	if jsonlIntegerBits(base) != 0 {
		return "integer"
	}
	if jsonlFloatBits(base) != 0 {
		return "float"
	}
	if jsonlBinaryField(base) || base == "BIT" && engine == "mysql" {
		return "binary"
	}
	switch base {
	case "NUMERIC", "DECIMAL":
		return "decimal"
	case "BOOLEAN":
		return "boolean"
	case "TEXT", "VARCHAR", "CHAR", "CHARACTER", "CHARACTER VARYING", "TINYTEXT", "MEDIUMTEXT", "LONGTEXT", "ENUM", "SET":
		return "text"
	case "DATE":
		return "date"
	case "TIME", "TIME WITHOUT TIME ZONE":
		return "time"
	case "DATETIME", "TIMESTAMP WITHOUT TIME ZONE":
		return "datetime"
	case "TIMESTAMP", "TIMESTAMP WITH TIME ZONE":
		return "timestamp"
	case "UUID":
		return "uuid"
	case "JSON", "JSONB":
		return "json"
	}
	return ""
}

// Project an overlong-value flag and omit the offending cell on the server.
// A large BLOB or text field therefore cannot allocate without bound in the
// client before its size is detected. Any set flag fails the whole snapshot.
func nativeDataStatement(engine string, item object, columns []nativeDataColumn) string {
	return nativeDataSelect(engine, item, columns) + " LIMIT " + strconv.Itoa(nativeDataMaxRows+1)
}

func nativeDataSelect(engine string, item object, columns []nativeDataColumn) string {
	projection := make([]string, 0, len(columns)+1)
	guards := make([]string, 0, len(columns))
	for _, column := range columns {
		name := quote(engine, column.Name)
		expression := name
		switch column.Kind {
		case "date", "time", "datetime", "timestamp", "uuid", "json":
			if engine == "postgres" {
				expression = "CAST(" + name + " AS text)"
			} else if column.Kind == "uuid" {
				expression = "CAST(" + name + " AS CHAR)"
			}
		}
		if column.Kind == "text" || column.Kind == "binary" || column.Kind == "json" {
			lengthOf := expression
			if engine == "mysql" && column.Kind != "binary" {
				lengthOf = "CONVERT(" + expression + " USING utf8mb4)"
			}
			guard := "OCTET_LENGTH(" + lengthOf + ")>" + strconv.Itoa(nativeDataMaxCellBytes)
			guards = append(guards, "COALESCE("+guard+",FALSE)")
			expression = "CASE WHEN " + guard + " THEN NULL ELSE " + expression + " END"
		}
		projection = append(projection, expression+" AS "+name)
	}
	guard := "FALSE"
	if len(guards) > 0 {
		guard = strings.Join(guards, " OR ")
	}
	projection = append(projection, guard)
	from := qualified(engine, item)
	if engine == "postgres" {
		from = "ONLY " + from
	}
	return "SELECT " + strings.Join(projection, ",") + " FROM " + from
}

func collectNativeDataRows(ctx context.Context, tx *sql.Tx, engine string, item object, columns []nativeDataColumn, primary []int, layout string) (*nativeDataSnapshot, error) {
	return withNativeDataRows(ctx, tx, nativeDataStatement(engine, item, columns), func(ctx context.Context, rows *sql.Rows) (*nativeDataSnapshot, error) {
		return decodeNativeDataRows(ctx, rows, columns, primary, layout)
	})
}

func withNativeDataRows[T any](ctx context.Context, tx *sql.Tx, query string, read func(context.Context, *sql.Rows) (T, error), args ...any) (T, error) {
	// The prepared MySQL binary protocol preserves exact FLOAT and unsigned values.
	var empty T
	statement, err := tx.PrepareContext(ctx, query)
	if err != nil {
		return empty, &nativeDataIssue{"target_unavailable"}
	}
	defer statement.Close()
	queryContext, cancel := context.WithCancel(ctx)
	rows, err := statement.QueryContext(queryContext, args...)
	if err != nil {
		cancel()
		return empty, &nativeDataIssue{"target_unavailable"}
	}
	defer rows.Close()
	defer cancel()
	return read(queryContext, rows)
}

func decodeNativeDataRows(ctx context.Context, rows *sql.Rows, columns []nativeDataColumn, primary []int, layout ...string) (*nativeDataSnapshot, error) {
	snapshot := &nativeDataSnapshot{Columns: columns, Rows: []nativeDataRow{}}
	if len(layout) != 0 {
		snapshot.LayoutRevision = layout[0]
	}
	head, err := json.Marshal(response{NativeDataSnapshot: snapshot})
	if err != nil {
		return nil, err
	}
	wireBytes := len(head) + 1
	err = walkNativeDataRows(ctx, rows, columns, primary, func(identity string, row nativeDataRow, _ []any) error {
		wire, err := json.Marshal(row)
		if err != nil {
			return err
		}
		wireBytes += len(wire)
		if len(snapshot.Rows) > 0 {
			wireBytes++ // Comma between the rows in the final reply.
		}
		if wireBytes > nativeDataOutputLimit {
			return &nativeDataIssue{"limit"}
		}
		snapshot.Rows = append(snapshot.Rows, row)
		return nil
	})
	if err != nil {
		return nil, err
	}
	return snapshot, nil
}

func walkNativeDataRows(ctx context.Context, rows *sql.Rows, columns []nativeDataColumn, primary []int, visit func(string, nativeDataRow, []any) error) error {
	return walkNativeDataFingerprints(ctx, rows, columns, primary, true, visit)
}

func walkNativeDataFingerprints(ctx context.Context, rows *sql.Rows, columns []nativeDataColumn, primary []int, preview bool, visit func(string, nativeDataRow, []any) error) error {
	if err := ctx.Err(); err != nil {
		return err
	}
	headers, err := rows.Columns()
	if err != nil || len(headers) != len(columns)+1 {
		return &nativeDataIssue{"target_unavailable"}
	}
	for i, column := range columns {
		if headers[i] != column.Name {
			return &nativeDataIssue{"target_unavailable"}
		}
	}
	order := nativeDataColumnOrder(columns)
	count, rawBytes := 0, 0
	var overlong bool
	values, destinations := make([]any, len(columns)), make([]any, len(columns)+1)
	for i := range values {
		destinations[i] = &values[i]
	}
	destinations[len(columns)] = &overlong
	seenKeys := make(map[string]bool)
	for rows.Next() {
		if err := ctx.Err(); err != nil {
			return err
		}
		if count == nativeDataMaxRows {
			return &nativeDataIssue{"limit"}
		}
		count++
		if err := rows.Scan(destinations...); err != nil {
			return err
		}
		if overlong {
			return &nativeDataIssue{"limit"}
		}
		row := nativeDataRow{Key: make([]string, len(primary)), Cells: make([]nativeDataCell, len(columns))}
		for i, column := range columns {
			if values[i] == nil && column.PrimaryKey != 0 {
				return &nativeDataIssue{"unsupported_key"}
			}
			cell, size, err := nativeDataCellFingerprint(column.Kind, values[i], preview)
			if err != nil {
				return err
			}
			rawBytes += size
			if rawBytes > nativeDataRawLimit {
				return &nativeDataIssue{"limit"}
			}
			row.Cells[i] = cell
		}
		for i, position := range primary {
			row.Key[i] = row.Cells[position].Digest
		}
		row.Revision = nativeDataRowRevision(columns, row.Cells, order)
		identity := strings.Join(row.Key, "")
		if seenKeys[identity] {
			return &nativeDataIssue{"unsupported_key"}
		}
		seenKeys[identity] = true
		if err := visit(identity, row, values); err != nil {
			return err
		}
	}
	if err := rows.Err(); err != nil {
		return fmt.Errorf("read native snapshot: %w", err)
	}
	return nil
}
