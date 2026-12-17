package main

import (
	"bytes"
	"context"
	"database/sql"
	"encoding/json"
	"errors"
	"math"
	"reflect"
	"slices"
	"strconv"
	"strings"
)

const (
	nativeDataScanOperation   = "native-data-scan"
	nativeDataScanMaxRows     = 1024
	nativeDataScanMaxKey      = 16
	nativeDataScanOutputLimit = 4 << 20
)

type nativeDataScanRequest struct {
	Limit   int           `json:"limit"`
	After   nativeDataKey `json:"after,omitempty"`
	Through nativeDataKey `json:"through,omitempty"`
	Shape   string        `json:"shape,omitempty"`
}

type nativeDataScan struct {
	Columns        []nativeDataColumn  `json:"columns"`
	Shape          string              `json:"shape"`
	LayoutRevision string              `json:"layout_revision,omitempty"`
	Through        nativeDataKey       `json:"through"`
	HasMore        bool                `json:"has_more"`
	Rows           []nativeDataScanRow `json:"rows"`
}

type nativeDataScanRow struct {
	Key      nativeDataKey `json:"key"`
	Revision string        `json:"revision"`
}

func (input *nativeDataScanRequest) UnmarshalJSON(data []byte) error {
	var wire struct {
		Limit   int             `json:"limit"`
		After   json.RawMessage `json:"after"`
		Through json.RawMessage `json:"through"`
		Shape   json.RawMessage `json:"shape"`
	}
	decoder := json.NewDecoder(bytes.NewReader(data))
	decoder.DisallowUnknownFields()
	if err := decoder.Decode(&wire); err != nil {
		return err
	}
	*input = nativeDataScanRequest{Limit: wire.Limit}
	if wire.After == nil && wire.Through == nil && wire.Shape == nil {
		return nil
	}
	invalid := errors.New("Invalid native data scan cursor.")
	if wire.After == nil || wire.Through == nil || wire.Shape == nil {
		return invalid
	}
	var err error
	if input.After, err = decodeNativeDataKey(wire.After); err != nil {
		return err
	}
	if input.Through, err = decodeNativeDataKey(wire.Through); err != nil {
		return err
	}
	if err := json.Unmarshal(wire.Shape, &input.Shape); err != nil || !validNativeTransferDigest(input.Shape) {
		return invalid
	}
	return nil
}

func decodeNativeDataSignedKey(raw json.RawMessage) ([]int64, error) {
	invalid := errors.New("Invalid signed primary key.")
	var parts []*int64
	if err := json.Unmarshal(raw, &parts); err != nil || len(parts) == 0 || len(parts) > nativeDataScanMaxKey {
		return nil, invalid
	}
	key := make([]int64, len(parts))
	for i, part := range parts {
		if part == nil {
			return nil, invalid
		}
		key[i] = *part
	}
	return key, nil
}

func validNativeDataScan(req request) bool {
	input := req.NativeDataScan
	if input == nil || !req.nativeInvocation || !reflect.DeepEqual(req, request{
		nativeInvocation: true, Operation: nativeDataScanOperation, Source: req.Source, Object: req.Object, NativeDataScan: input,
	}) || !req.Source.ReadOnly || req.Source.Path != "" || req.Source.Engine != "postgres" && req.Source.Engine != "mysql" ||
		!validNativeTransferTable(req.Object) || input.Limit < 1 || input.Limit > nativeDataScanMaxRows {
		return false
	}
	if input.After == nil && input.Through == nil {
		return input.Shape == ""
	}
	return len(input.After) != 0 && len(input.After) <= nativeDataScanMaxKey && input.After.sameShape(input.Through) &&
		input.After.supportsEngine(req.Source.Engine) &&
		compareNativeDataKeys(input.After, input.Through) < 0 && validNativeTransferDigest(input.Shape)
}

func executeNativeDataScan(ctx context.Context, req request) response {
	if !validNativeDataScan(req) {
		return nativeDataIssueResponse("invalid_request")
	}
	ctx, cancel := context.WithTimeout(ctx, operationTimeout(req.Operation))
	defer cancel()
	db, err := connect(req.Source, req.Operation)
	if err != nil {
		return nativeDataIssueResponse("target_unavailable")
	}
	defer db.Close()
	page, err := readNativeDataScan(ctx, db, req)
	if err == nil {
		result := response{NativeDataScan: page}
		wire, err := json.Marshal(result)
		if err != nil {
			return nativeDataIssueResponse("failed")
		}
		if len(wire) > nativeDataScanOutputLimit {
			return nativeDataIssueResponse("limit")
		}
		return result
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

type nativeDataKeyBounds struct {
	min      int64
	max      int64
	uuid     bool
	unsigned bool
}

func nativeDataScanKeyBounds(engine string, field nativeDataColumn) (nativeDataKeyBounds, bool) {
	if field.Kind != "integer" {
		return nativeDataKeyBounds{}, false
	}
	spelling := field.DataType
	var unsigned bool
	switch engine {
	case "postgres":
		if spelling != "smallint" && spelling != "integer" && spelling != "bigint" {
			return nativeDataKeyBounds{}, false
		}
	case "mysql":
		spelling, unsigned = strings.CutSuffix(spelling, " unsigned")
		var width string
		var explicit bool
		spelling, width, explicit = strings.Cut(spelling, "(")
		if explicit {
			value, suffix := strings.CutSuffix(width, ")")
			if _, valid := mysqlAppendTypeNumber(value, 1, 255); !suffix || !valid {
				return nativeDataKeyBounds{}, false
			}
		}
		switch spelling {
		case "tinyint", "smallint", "mediumint", "int", "bigint":
		default:
			return nativeDataKeyBounds{}, false
		}
	default:
		return nativeDataKeyBounds{}, false
	}
	bits := jsonlIntegerBits(strings.ToUpper(spelling))
	if unsigned {
		if bits == 64 {
			return nativeDataKeyBounds{unsigned: true}, true
		}
		return nativeDataKeyBounds{min: 0, max: 1<<bits - 1}, true
	}
	maximum := int64(math.MaxInt64) >> (64 - bits)
	return nativeDataKeyBounds{min: -maximum - 1, max: maximum}, true
}

func nativeDataScanKeyFits(key nativeDataKey, bounds []nativeDataKeyBounds) bool {
	if len(key) != len(bounds) {
		return false
	}
	for i, bound := range bounds {
		part := key[i]
		if part.isUnsigned != bound.unsigned {
			return false
		}
		if bound.uuid {
			if !canonicalNativeDataUUID(part.uuid) {
				return false
			}
		} else if part.uuid != "" || !bound.unsigned && (part.integer < bound.min || part.integer > bound.max) {
			return false
		}
	}
	return true
}

func readNativeDataScan(ctx context.Context, db *sql.DB, req request) (*nativeDataScan, error) {
	tx, err := db.BeginTx(ctx, &sql.TxOptions{ReadOnly: true, Isolation: sql.LevelRepeatableRead})
	if err != nil {
		return nil, &nativeDataIssue{"target_unavailable"}
	}
	defer tx.Rollback()
	engine, item, input := req.Source.Engine, req.Object, req.NativeDataScan
	// MySQL's inventory and range proof both need the declared PRIMARY key.
	// Read the ordered form once under the same metadata read lock.
	columns, primary, err := nativeDataInventoryWithPrimaryOrder(ctx, tx, engine, item, true)
	if err != nil {
		var issue *nativeDataIssue
		if input.Shape != "" && errors.As(err, &issue) &&
			(issue.Code == "unsupported_key" || issue.Code == "unsupported_type" || issue.Code == "limit") {
			return nil, &nativeDataIssue{"stale"}
		}
		return nil, err
	}
	shape, err := migrationHash(struct {
		Version int
		Source  source
		Object  object
		Columns []nativeDataColumn
	}{1, req.Source.withoutCredentials(), item, columns})
	if err != nil {
		return nil, err
	}
	if input.Shape != "" && input.Shape != shape {
		return nil, &nativeDataIssue{"stale"}
	}
	names, bounds, err := nativeDataKeyFields(engine, columns, primary)
	if err != nil {
		return nil, err
	}
	if engine == "postgres" {
		if err := verifyPostgresNativeScanIndex(ctx, tx, item, len(names)); err != nil {
			return nil, err
		}
	}

	page := &nativeDataScan{Columns: columns, Shape: shape, Through: input.Through, Rows: []nativeDataScanRow{}}
	if input.After == nil {
		page.Through, err = nativeDataScanHighWater(ctx, tx, engine, item, names, bounds)
		if err != nil {
			return nil, err
		}
		if page.Through != nil && !nativeDataScanKeyFits(page.Through, bounds) {
			return nil, &nativeDataIssue{"unsupported_key"}
		}
	} else if !nativeDataScanKeyFits(input.After, bounds) || !nativeDataScanKeyFits(input.Through, bounds) {
		return nil, &nativeDataIssue{"invalid_request"}
	}
	if page.Through != nil {
		binds := dataBindings{engine: engine}
		query := nativeDataScanStatement(&binds, item, columns, names, input.After, page.Through, input.Limit)
		_, err = withNativeDataRows(ctx, tx, query, func(ctx context.Context, rows *sql.Rows) (struct{}, error) {
			last := input.After
			err := walkNativeDataFingerprints(ctx, rows, columns, primary, false, func(_ string, row nativeDataRow, raw []any) error {
				key := make(nativeDataKey, len(primary))
				for i, pos := range primary {
					value, ok := nativeDataReadKeyPart(raw[pos], bounds[i])
					if !ok {
						return &nativeDataIssue{"unsupported_key"}
					}
					key[i] = value
				}
				if last != nil && compareNativeDataKeys(last, key) >= 0 ||
					compareNativeDataKeys(key, page.Through) > 0 || page.HasMore {
					return &nativeDataIssue{"unsupported_key"}
				}
				last = key
				if len(page.Rows) == input.Limit {
					page.HasMore = true
				} else {
					page.Rows = append(page.Rows, nativeDataScanRow{key, row.Revision})
				}
				return nil
			})
			return struct{}{}, err
		}, binds.args...)
		if err != nil {
			return nil, err
		}
	}
	if input.After == nil && page.Through != nil && !page.HasMore &&
		(len(page.Rows) == 0 || !slices.Equal(page.Rows[len(page.Rows)-1].Key, page.Through)) {
		return nil, &nativeDataIssue{"unsupported_key"}
	}
	if input.After == nil {
		// Optional transfer evidence must come from the same snapshot as the
		// first page. A metadata grant failure does not invalidate the read.
		page.LayoutRevision, _ = nativeDataLayout(ctx, tx, req.Source, item, columns)
		if err := ctx.Err(); err != nil {
			return nil, err
		}
	}
	if err := tx.Rollback(); err != nil {
		return nil, err
	}
	return page, nil
}

func nativeDataIndexedPrimary(ctx context.Context, tx *sql.Tx, engine string, item object, columns []nativeDataColumn, primary []int) ([]string, []nativeDataKeyBounds, error) {
	names, bounds, err := nativeDataKeyFields(engine, columns, primary)
	if err != nil {
		return nil, nil, err
	}
	if engine == "mysql" {
		keys, err := mysqlReadPrimaryKey(ctx, tx, item, true)
		if err != nil || !slices.Equal(keys, names) {
			return nil, nil, &nativeDataIssue{"unsupported_key"}
		}
	} else if err := verifyPostgresNativeScanIndex(ctx, tx, item, len(names)); err != nil {
		return nil, nil, err
	}
	return names, bounds, nil
}

func nativeDataKeyFields(engine string, columns []nativeDataColumn, primary []int) ([]string, []nativeDataKeyBounds, error) {
	if len(primary) == 0 || len(primary) > nativeDataScanMaxKey {
		return nil, nil, &nativeDataIssue{"unsupported_key"}
	}
	names := make([]string, len(primary))
	bounds := make([]nativeDataKeyBounds, len(primary))
	for i, pos := range primary {
		field := columns[pos]
		names[i] = field.Name
		if engine == "postgres" && field.Kind == "uuid" && field.DataType == "uuid" {
			bounds[i].uuid = true
		} else {
			bound, ok := nativeDataScanKeyBounds(engine, field)
			if !ok {
				return nil, nil, &nativeDataIssue{"unsupported_key"}
			}
			bounds[i] = bound
		}
	}
	return names, bounds, nil
}

func verifyPostgresNativeScanIndex(ctx context.Context, tx *sql.Tx, item object, keyCount int) error {
	const query = `SELECT count(*)=$3 AND COALESCE(bool_and(
		am.amname='btree' AND op.opcdefault AND op.opcintype=a.atttypid AND a.atttypid IN (
			'pg_catalog.int2'::pg_catalog.regtype,'pg_catalog.int4'::pg_catalog.regtype,
			'pg_catalog.int8'::pg_catalog.regtype,'pg_catalog.uuid'::pg_catalog.regtype
		) AND
		op.opcnamespace='pg_catalog'::pg_catalog.regnamespace AND i.indoption[(k.pos-1)::int]=0
	),false)
	FROM pg_catalog.pg_index i JOIN pg_catalog.pg_class t ON t.oid=i.indrelid
	JOIN pg_catalog.pg_namespace n ON n.oid=t.relnamespace
	JOIN pg_catalog.pg_class ix ON ix.oid=i.indexrelid
	JOIN pg_catalog.pg_am am ON am.oid=ix.relam
	CROSS JOIN LATERAL pg_catalog.unnest(i.indkey) WITH ORDINALITY k(attnum,pos)
	JOIN pg_catalog.pg_attribute a ON a.attrelid=t.oid AND a.attnum=k.attnum
	JOIN pg_catalog.pg_opclass op ON op.oid=i.indclass[(k.pos-1)::int]
	WHERE n.nspname=$1 AND t.relname=$2 AND i.indisprimary AND i.indisvalid AND i.indisready
	  AND i.indislive AND i.indisunique AND k.pos<=i.indnkeyatts`
	var standard bool
	if err := tx.QueryRowContext(ctx, query, item.Schema, item.Name, keyCount).Scan(&standard); err != nil {
		return &nativeDataIssue{"target_unavailable"}
	}
	if !standard {
		return &nativeDataIssue{"unsupported_key"}
	}
	return nil
}

func nativeDataScanInt(value any) (int64, bool) {
	if n, ok := value.(int64); ok {
		return n, true
	}
	text, ok := nativeDataText(value)
	if !ok {
		return 0, false
	}
	n, err := strconv.ParseInt(text, 10, 64)
	return n, err == nil
}

func nativeDataScanHighWater(ctx context.Context, tx *sql.Tx, engine string, item object, names []string, bounds []nativeDataKeyBounds) (nativeDataKey, error) {
	raw, dest := make([]any, len(names)), make([]any, len(names))
	columns, ordering := make([]string, len(names)), make([]string, len(names))
	for i, name := range names {
		dest[i] = &raw[i]
		columns[i] = quote(engine, name)
		ordering[i] = columns[i] + " DESC"
	}
	from := qualified(engine, item)
	if engine == "postgres" {
		from = "ONLY " + from
	} else {
		from += nativeMySQLScanIndex
	}
	err := tx.QueryRowContext(ctx, "SELECT "+strings.Join(columns, ",")+" FROM "+from+
		" ORDER BY "+strings.Join(ordering, ",")+" LIMIT 1").Scan(dest...)
	if errors.Is(err, sql.ErrNoRows) {
		return nil, nil
	}
	if err != nil {
		return nil, &nativeDataIssue{"target_unavailable"}
	}
	key := make(nativeDataKey, len(raw))
	for i, value := range raw {
		part, ok := nativeDataReadKeyPart(value, bounds[i])
		if !ok {
			return nil, &nativeDataIssue{"unsupported_key"}
		}
		key[i] = part
	}
	return key, nil
}

const nativeMySQLScanIndex = " FORCE INDEX (`PRIMARY`)"

func nativeDataScanStatement(binds *dataBindings, item object, columns []nativeDataColumn, names []string, after, through nativeDataKey, limit int) string {
	query := nativeDataSelect(binds.engine, item, columns)
	if binds.engine == "mysql" {
		query += nativeMySQLScanIndex
	}
	key := make([]string, len(names))
	for i, name := range names {
		key[i] = quote(binds.engine, name)
	}
	bounds := make([]string, 0, 2)
	if after != nil {
		bounds = append(bounds, nativeDataScanBound(binds, key, after, ">", ">"))
	}
	bounds = append(bounds, nativeDataScanBound(binds, key, through, "<", "<="))
	return query + " WHERE " + strings.Join(bounds, " AND ") + " ORDER BY " + strings.Join(key, ",") + " LIMIT " + binds.add(int64(limit+1))
}

func nativeDataScanBound(binds *dataBindings, key []string, values nativeDataKey, compare, final string) string {
	if len(key) == 1 {
		return key[0] + final + values[0].bind(binds)
	}
	if binds.engine == "postgres" {
		params := make([]string, len(values))
		for i, value := range values {
			params[i] = value.bind(binds)
		}
		return "(" + strings.Join(key, ",") + ")" + final + "(" + strings.Join(params, ",") + ")"
	}
	// Oracle and MariaDB can use all parts of the primary index for
	// prefix equalities with a terminal inequality.
	terms := make([]string, len(key))
	for i, name := range key {
		prefix := make([]string, 0, i+1)
		for j := 0; j < i; j++ {
			prefix = append(prefix, key[j]+"="+values[j].bind(binds))
		}
		op := compare
		if i == len(key)-1 {
			op = final
		}
		prefix = append(prefix, name+op+values[i].bind(binds))
		terms[i] = "(" + strings.Join(prefix, " AND ") + ")"
	}
	return "(" + strings.Join(terms, " OR ") + ")"
}
