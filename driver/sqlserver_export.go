package main

import (
	"context"
	"database/sql"
	"errors"
	"fmt"
	"io"
	"slices"
	"strings"
	"unicode/utf8"
)

const (
	sqlServerExportCellBytes = 512 * 1024
	sqlServerExportRowBytes  = 2 * 1024 * 1024
	sqlServerExportSentinel  = "__dataflect_export_oversized"
)

var errSQLServerExportTooLarge = errors.New("A SQL Server export row exceeds its value size limits.")
var errSQLServerExportShape = errors.New("SQL Server did not return the approved export fields.")

type sqlServerExportGuard struct {
	names []string
}

func (g *sqlServerExportGuard) resultNames(names []string) ([]string, error) {
	if len(names) != len(g.names)+1 || names[len(names)-1] != sqlServerExportSentinel || !slices.Equal(names[:len(g.names)], g.names) {
		return nil, errSQLServerExportShape
	}
	return names[:len(g.names)], nil
}

func (g *sqlServerExportGuard) verifyRow(values []any) error {
	if len(values) != len(g.names)+1 {
		return errSQLServerExportShape
	}
	oversized, ok := values[len(g.names)].(bool)
	if !ok {
		return errSQLServerExportShape
	}
	if oversized {
		return errSQLServerExportTooLarge
	}
	return nil
}

func decodeSQLServerExportRequest(incoming nativeExportRequest, operation string, native bool) (request, error) {
	if !native || !isNativeExportOperation(operation) || incoming.Operation != operation || !validSQLServerSource(incoming.Source) ||
		(incoming.SQL == nil) == (incoming.Object == nil) {
		return request{}, errSQLServerRequest
	}
	req := request{Source: incoming.Source, Operation: operation}
	if incoming.SQL != nil {
		if incoming.Browse != nil {
			return request{}, errSQLServerRequest
		}
		req.SQL, req.Parameters = *incoming.SQL, incoming.Parameters
		return req, validateReadSQLSize(req.SQL)
	}
	item := *incoming.Object
	if incoming.Parameters != nil || item.Kind != "table" || !validSQLServerIdentifier(item.Schema) || !validSQLServerIdentifier(item.Name) {
		return request{}, errSQLServerRequest
	}
	if incoming.Browse != nil && !validSQLServerExportBrowse(*incoming.Browse) {
		return request{}, errSQLServerRequest
	}
	req.Object, req.Browse = item, incoming.Browse
	return req, nil
}

func validSQLServerExportBrowse(browse remoteBrowse) bool {
	if browse.Page != 0 || len(browse.Filters) > dataFilterLimit || len(browse.Sorts) > dataSortLimit || !validBrowseSearch(browse.Search) {
		return false
	}
	for _, filter := range browse.Filters {
		if !validSQLServerIdentifier(filter.Column) || filter.Value == "" || len(filter.Value) > dataFilterTermLimit ||
			!utf8.ValidString(filter.Value) || strings.ContainsRune(filter.Value, 0) {
			return false
		}
	}
	seen := make(map[string]bool, len(browse.Sorts))
	for _, sort := range browse.Sorts {
		if !validSQLServerIdentifier(sort.Column) || seen[sort.Column] {
			return false
		}
		seen[sort.Column] = true
	}
	return true
}

func runSQLServerNativeExport(ctx context.Context, req request, output io.Writer) (int, error) {
	plan := sqlServerSelect{item: req.Object, star: true}
	browse := req.Browse
	if req.SQL != "" {
		var required []string
		var err error
		plan, required, err = prepareSQLServerSelect(req.SQL, req.Parameters)
		if err != nil {
			return 0, err
		}
		if len(required) != 0 {
			return 0, errSQLServerUnsupportedSelect
		}
	} else if browse == nil {
		// Preserve the table browser's default complete primary-key ordering.
		browse = &remoteBrowse{}
	}
	plan.item.Kind = "table"
	session, err := connectVerifiedSQLServer(ctx, req.Source)
	if err != nil {
		return 0, err
	}
	count, streamErr := streamSQLServerNativeExport(ctx, session.conn, plan, browse, formatForExport(req.Operation), output)
	if err := errors.Join(streamErr, session.close()); err != nil {
		return 0, err
	}
	return count, nil
}

func streamSQLServerNativeExport(ctx context.Context, db queryer, plan sqlServerSelect, browse *remoteBrowse, format exportFormat, output io.Writer) (int, error) {
	before, err := readSQLServerSelectTable(ctx, db, plan.item)
	if err != nil {
		return 0, err
	}
	columns, err := sqlServerBrowseColumns(ctx, db, plan.item)
	if err != nil {
		return 0, err
	}
	statement, args, guard, err := buildSQLServerExport(plan, columns, browse)
	if err != nil {
		return 0, err
	}
	count, err := streamExportRowsWithOptions(ctx, output, "sqlserver", format, exportStreamOptions{guard: &guard}, func(ctx context.Context) (*sql.Rows, error) {
		return db.QueryContext(ctx, statement, args...)
	})
	if err != nil {
		return 0, err
	}
	after, err := readSQLServerSelectTable(ctx, db, plan.item)
	if err != nil {
		return 0, err
	}
	if !before.matches(after) {
		return 0, errSQLServerExportShape
	}
	return count, nil
}

func buildSQLServerExport(plan sqlServerSelect, columns []sqlServerColumn, browse *remoteBrowse) (string, []any, sqlServerExportGuard, error) {
	if len(plan.counts) != 0 {
		if browse != nil {
			return "", nil, sqlServerExportGuard{}, errSQLServerUnsupportedSelect
		}
		statement, args, names, err := buildSQLServerCountSelect(plan, columns, true)
		return statement, args, sqlServerExportGuard{names: names}, err
	}
	known, names, err := sqlServerSelectColumns(plan, columns)
	if err != nil || len(names) > transferMaxFields {
		return "", nil, sqlServerExportGuard{}, errSQLServerUnsupportedSelect
	}
	var where string
	var order []string
	var args []any
	if browse == nil {
		where, order, args, err = sqlServerSelectClauses(plan, known)
	} else {
		if plan.page != nil {
			return "", nil, sqlServerExportGuard{}, errSQLServerUnsupportedSelect
		}
		var predicates []string
		predicates, order, args, err = sqlServerExportBrowseClauses(*browse, known)
		where = strings.Join(predicates, " AND ")
	}
	if err != nil {
		return "", nil, sqlServerExportGuard{}, err
	}
	limit, args, err := plan.bindRowLimit(transferMaxRows+1, order, args)
	if err != nil {
		return "", nil, sqlServerExportGuard{}, err
	}
	fields := make([]sqlServerColumn, len(names))
	for index, name := range names {
		fields[index] = known[name]
	}
	relation := sqlServerIdentifier(plan.item.Schema) + "." + sqlServerIdentifier(plan.item.Name) + " AS [cy_src]"
	statement := sqlServerGuardedExportSelect(limit.prefix, relation, fields, names)
	return addSQLServerSelectClauses(statement, where, order, limit.suffix), args, sqlServerExportGuard{names: names}, nil
}

func sqlServerGuardedExportSelect(prefix, relation string, fields []sqlServerColumn, names []string) string {
	projection := make([]string, 0, len(names)+1)
	sizes := make([]string, 0, len(names))
	conditions := make([]string, 0, len(names)+1)
	for index, field := range fields {
		value := sqlServerExportValue(field)
		size := "COALESCE(CONVERT(bigint,DATALENGTH(" + value + ")),0)"
		sizes = append(sizes, size)
		conditions = append(conditions, fmt.Sprintf("%s>%d", size, sqlServerExportCellBytes))
		projection = append(projection, "CASE WHEN [cy_guard].[oversized]=0 THEN "+value+" END AS "+sqlServerIdentifier(names[index]))
	}
	conditions = append(conditions, fmt.Sprintf("(%s)>%d", strings.Join(sizes, "+"), sqlServerExportRowBytes))
	projection = append(projection, "[cy_guard].[oversized] AS "+sqlServerIdentifier(sqlServerExportSentinel))
	return fmt.Sprintf("SELECT %s%s FROM %s CROSS APPLY (VALUES (CAST(CASE WHEN %s THEN 1 ELSE 0 END AS bit))) AS [cy_guard]([oversized])",
		prefix, strings.Join(projection, ","), relation, strings.Join(conditions, " OR "))
}

func sqlServerExportValue(column sqlServerColumn) string {
	name := "[cy_src]." + sqlServerIdentifier(column.name)
	switch column.typeID {
	case 35, 99, 167, 175, 231, 239:
		return "CONVERT(nvarchar(max)," + name + ")"
	case 34, 165, 173, 189:
		return "CONVERT(varbinary(max)," + name + ")"
	case sqlServerTypeUniqueIdentifier:
		return "CONVERT(char(36)," + name + ")"
	case 60:
		return "CONVERT(decimal(19,4)," + name + ")"
	case 122:
		return "CONVERT(decimal(10,4)," + name + ")"
	default:
		return name
	}
}

func sqlServerExportBrowseClauses(browse remoteBrowse, known map[string]sqlServerColumn) ([]string, []string, []any, error) {
	if !validSQLServerExportBrowse(browse) {
		return nil, nil, nil, errSQLServerRequest
	}
	var predicates, order []string
	var args []any
	for index, filter := range browse.Filters {
		column, exists := known[filter.Column]
		if !exists || sqlServerBinary(column.typeID) {
			return nil, nil, nil, errSQLServerUnsupportedSelect
		}
		parameter := fmt.Sprintf("term%d", index)
		args = append(args, sql.Named(parameter, filter.Value))
		predicates = append(predicates, "CHARINDEX(@"+parameter+",CONVERT(nvarchar(max),[cy_src]."+sqlServerIdentifier(column.name)+") COLLATE Latin1_General_100_CI_AS_SC)>0")
	}
	if browse.Search != "" {
		searchable := make([]string, 0, len(known))
		for name, column := range known {
			if !sqlServerBinary(column.typeID) {
				searchable = append(searchable, name)
			}
		}
		slices.Sort(searchable)
		var err error
		predicates, args, err = sqlServerAppendBrowseSearch(predicates, args, searchable, browse.Search)
		if err != nil {
			return nil, nil, nil, err
		}
	}
	sorted := make(map[string]bool, len(browse.Sorts))
	for _, sort := range browse.Sorts {
		column, exists := known[sort.Column]
		if !exists || column.typeID == 34 || column.typeID == 35 || column.typeID == 99 {
			return nil, nil, nil, errSQLServerUnsupportedSelect
		}
		direction := " ASC"
		if sort.Descending {
			direction = " DESC"
		}
		order = append(order, "[cy_src]."+sqlServerIdentifier(column.name)+direction)
		sorted[column.name] = true
	}
	keys := make(map[int]string)
	for _, column := range known {
		if column.key > 0 {
			keys[column.key] = column.name
		}
	}
	for position := 1; position <= len(keys); position++ {
		name := keys[position]
		if name == "" {
			break
		}
		if !sorted[name] {
			order = append(order, "[cy_src]."+sqlServerIdentifier(name)+" ASC")
		}
	}
	return predicates, order, args, nil
}
