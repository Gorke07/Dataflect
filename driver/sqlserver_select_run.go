package main

import (
	"context"
	"database/sql"
	"fmt"
	"math"
	"slices"
	"strconv"
	"strings"
	"time"
)

func validSQLServerPreviewRequest(req *request) bool {
	return req.Object == (object{}) && req.Browse == nil && req.Page == 0 && req.Filters == nil && req.Sorts == nil && req.SelectColumns == nil &&
		req.ObjectSearch == (objectSearch{}) && req.SchemaName == nil && req.IndexName == nil && req.TriggerName == nil &&
		req.Transfer.Path == "" && req.Transfer.ReviewedDigest == "" && req.Transfer.Columns == nil && req.QueryBundle == nil && req.PreviewCSV == nil &&
		req.ConnectionTemplate == nil && req.Row == nil && req.Field == "" && req.FieldKind == "" && req.Changes == nil &&
		req.ReviewedChangeDigest == "" && req.Migration == nil && req.NativeMigration == nil && req.NativeSQLWrite == nil &&
		req.NativeDataTransfer == nil && req.NativeDataScan == nil && req.NativeDataProbe == nil && req.NativeImport == nil
}

type sqlServerSelectTableIdentity struct {
	objectID int
	created  time.Time
	modified time.Time
}

const sqlServerSelectLocalTable = "SELECT o.object_id,o.create_date,o.modify_date\n\t" +
	sqlServerLocalTableJoin + sqlServerUserRelations + sqlServerExactObject + sqlServerOrdinaryTable + sqlServerReadableRelation

func readSQLServerSelectTable(ctx context.Context, db queryer, item object) (sqlServerSelectTableIdentity, error) {
	var identity sqlServerSelectTableIdentity
	rows, err := db.QueryContext(ctx, sqlServerSelectLocalTable, sql.Named("schema", item.Schema), sql.Named("name", item.Name), sql.Named("kind", "U"))
	if err != nil {
		return identity, err
	}
	defer rows.Close()
	if !rows.Next() {
		if err := rows.Err(); err != nil {
			return identity, err
		}
		return identity, errSQLServerUnsupportedSelect
	}
	if err := rows.Scan(&identity.objectID, &identity.created, &identity.modified); err != nil {
		return identity, err
	}
	if identity.objectID <= 0 || rows.Next() {
		return identity, errSQLServerUnsupportedSelect
	}
	return identity, rows.Err()
}

func runSQLServerSelect(ctx context.Context, db queryer, plan sqlServerSelect) (response, error) {
	plan.item.Kind = "table"
	before, err := readSQLServerSelectTable(ctx, db, plan.item)
	if err != nil {
		return response{}, err
	}
	columns, err := sqlServerBrowseColumns(ctx, db, plan.item)
	if err != nil {
		return response{}, err
	}
	statement, args, names, hidden, err := buildSQLServerSelect(plan, columns)
	if err != nil {
		return response{}, err
	}
	started := time.Now()
	rows, err := db.QueryContext(ctx, statement, args...)
	if err != nil {
		return response{}, err
	}
	grid, err := collectGridWithBudget(rows, "sqlserver", queryLimit, queryPreviewGridBytes)
	if err != nil {
		return response{}, err
	}
	grid.HiddenColumns = hidden
	result := timedQueryGrid(grid, nil, started)
	if !slices.Equal(grid.Columns, names) {
		return response{}, errSQLServerUnsupportedSelect
	}
	// Detect ordinary concurrent DDL and withhold observations from stale
	// catalog state. This is not a lock on a server administrator's DDL.
	after, err := readSQLServerSelectTable(ctx, db, plan.item)
	if err != nil {
		return response{}, err
	}
	if !before.matches(after) {
		return response{}, errSQLServerUnsupportedSelect
	}
	return result, nil
}

func (identity sqlServerSelectTableIdentity) matches(other sqlServerSelectTableIdentity) bool {
	return identity.objectID == other.objectID && identity.created.Equal(other.created) && identity.modified.Equal(other.modified)
}

func buildSQLServerSelect(plan sqlServerSelect, columns []sqlServerColumn) (string, []any, []string, int, error) {
	if len(plan.counts) != 0 {
		statement, args, names, err := buildSQLServerCountSelect(plan, columns, false)
		return statement, args, names, 0, err
	}
	unsupported := func() (string, []any, []string, int, error) { return "", nil, nil, 0, errSQLServerUnsupportedSelect }
	known, projected, err := sqlServerSelectColumns(plan, columns)
	if err != nil || !plan.star && len(projected) > columnLimit {
		return unsupported()
	}
	visible := projected[:min(len(projected), columnLimit)]
	var projection []string
	for _, name := range visible {
		projection = append(projection, sqlServerProjection(known[name]))
	}
	where, order, args, err := sqlServerSelectClauses(plan, known)
	if err != nil {
		return unsupported()
	}
	limit, args, err := plan.bindRowLimit(queryLimit+1, order, args)
	if err != nil {
		return unsupported()
	}
	statement := fmt.Sprintf("SELECT %s%s FROM %s.%s AS [cy_src]", limit.prefix,
		strings.Join(projection, ","), sqlServerIdentifier(plan.item.Schema), sqlServerIdentifier(plan.item.Name))
	return addSQLServerSelectClauses(statement, where, order, limit.suffix), args, visible, len(projected) - len(visible), nil
}

func buildSQLServerCountSelect(plan sqlServerSelect, columns []sqlServerColumn, export bool) (string, []any, []string, error) {
	unsupported := func() (string, []any, []string, error) { return "", nil, nil, errSQLServerUnsupportedSelect }
	grouped := len(plan.columns) != 0
	if len(plan.counts) == 0 || len(plan.counts) > sqlServerSelectCountLimit || plan.star ||
		grouped && !validSQLServerGroupKeys(plan.columns) || !grouped && (len(plan.sorts) != 0 || plan.page != nil) {
		return unsupported()
	}
	known, _, err := sqlServerSelectColumns(plan, columns)
	if err != nil {
		return unsupported()
	}
	readable := make(map[string]int, len(columns))
	for _, column := range columns {
		if !column.readable || !validSQLServerIdentifier(column.name) {
			continue
		}
		if _, exists := readable[column.name]; exists {
			return unsupported()
		}
		readable[column.name] = column.typeID
	}
	if len(readable) == 0 {
		return unsupported()
	}
	projection := make([]string, 0, len(plan.counts)+1)
	names := make([]string, 0, len(plan.counts))
	for index, count := range plan.counts {
		if count.kind != sqlServerCountRows && count.kind != sqlServerCountRowsBig || !validSQLServerCountName(count.name, plan.columns, plan.counts[:index]) {
			return unsupported()
		}
		operand := "*"
		if count.column != "" {
			typeID, ok := readable[count.column]
			if !ok || sqlServerLegacyLOB(typeID) || count.distinct && !sqlServerComparableColumn(typeID) {
				return unsupported()
			}
			operand = "[cy_src]." + sqlServerIdentifier(count.column)
		}
		if count.distinct {
			if count.column == "" {
				return unsupported()
			}
			operand = "DISTINCT " + operand
		}
		projection = append(projection, string(count.kind)+"("+operand+")")
		names = append(names, count.name)
	}
	if grouped {
		return buildSQLServerGroupedCountSelect(plan, known, projection, export)
	}
	for index, name := range names {
		projection[index] += " AS " + sqlServerIdentifier(name)
	}
	if export {
		// COUNT returns only a bounded scalar. Keep the stream shape guard
		// without applying the row-size guard to every source row.
		projection = append(projection, "CAST(0 AS bit) AS "+sqlServerIdentifier(sqlServerExportSentinel))
	}
	where, order, args, err := sqlServerSelectClauses(plan, known)
	if err != nil {
		return unsupported()
	}
	top, args, err := plan.bindTop(1, args)
	if err != nil {
		return unsupported()
	}
	statement := fmt.Sprintf("SELECT TOP (%s) %s FROM %s.%s AS [cy_src]", top,
		strings.Join(projection, ","), sqlServerIdentifier(plan.item.Schema), sqlServerIdentifier(plan.item.Name))
	return addSQLServerSelectClauses(statement, where, order, ""), args, names, nil
}

func sqlServerLegacyLOB(typeID int) bool {
	return typeID == 34 || typeID == 35 || typeID == 99 // image, text, ntext
}

func sqlServerComparableColumn(typeID int) bool {
	_, supported := sqlServerProjectionKinds[typeID]
	return supported && !sqlServerLegacyLOB(typeID)
}

func buildSQLServerGroupedCountSelect(plan sqlServerSelect, known map[string]sqlServerColumn, counts []string, export bool) (string, []any, []string, error) {
	var inner, keys, names []string
	var fields []sqlServerColumn
	addField := func(expression, name string, typeID int) {
		// Internal ordinal names keep the derived table unambiguous even
		// when the database collation treats distinct user aliases as equal.
		alias := fmt.Sprintf("cy_value%d", len(fields))
		inner = append(inner, expression+" AS "+sqlServerIdentifier(alias))
		fields = append(fields, sqlServerColumn{name: alias, typeID: typeID})
		names = append(names, name)
	}
	for _, key := range plan.columns {
		column, ok := known[key]
		if !ok || !sqlServerComparableColumn(column.typeID) {
			return "", nil, nil, errSQLServerUnsupportedSelect
		}
		raw := "[cy_src]." + sqlServerIdentifier(column.name)
		addField(raw, key, column.typeID)
		keys = append(keys, raw)
	}
	for index, count := range plan.counts {
		typeID := 56 // COUNT returns int
		if count.kind == sqlServerCountRowsBig {
			typeID = 127 // COUNT_BIG returns bigint
		}
		addField(counts[index], count.name, typeID)
	}
	order, err := sqlServerGroupedCountOrder(plan, names, fields)
	if err != nil {
		return "", nil, nil, err
	}
	// Filter source rows using only real catalog columns. Output sorts
	// resolve against the grouped projection instead.
	plan.sorts = nil
	where, _, args, err := sqlServerSelectClauses(plan, known)
	if err != nil {
		return "", nil, nil, err
	}
	maxRows := queryLimit + 1
	if export {
		maxRows = transferMaxRows + 1
	}
	limit, args, err := plan.bindRowLimit(maxRows, order, args)
	if err != nil {
		return "", nil, nil, err
	}
	relation := "SELECT " + strings.Join(inner, ",") + " FROM " + sqlServerIdentifier(plan.item.Schema) + "." + sqlServerIdentifier(plan.item.Name) + " AS [cy_src]"
	if where != "" {
		relation += " WHERE " + where
	}
	relation = "(" + relation + " GROUP BY " + strings.Join(keys, ",") + ") AS [cy_src]"
	if export {
		statement := sqlServerGuardedExportSelect(limit.prefix, relation, fields, names)
		return addSQLServerSelectClauses(statement, "", order, limit.suffix), args, names, nil
	}
	projection := make([]string, 0, len(fields))
	for index, field := range fields {
		projection = append(projection, sqlServerProjectionAs(field, names[index]))
	}
	statement := "SELECT " + limit.prefix + strings.Join(projection, ",") + " FROM " + relation
	return addSQLServerSelectClauses(statement, "", order, limit.suffix), args, names, nil
}

func sqlServerGroupedCountOrder(plan sqlServerSelect, names []string, fields []sqlServerColumn) ([]string, error) {
	if len(plan.sorts) > dataSortLimit {
		return nil, errSQLServerUnsupportedSelect
	}
	var order []string
	sorted := make(map[int]bool, len(plan.sorts))
	for _, sort := range plan.sorts {
		index := slices.Index(names, sort.Column)
		if index < 0 || sorted[index] {
			return nil, errSQLServerUnsupportedSelect
		}
		direction := " ASC"
		if sort.Descending {
			direction = " DESC"
		}
		order = append(order, "[cy_src]."+sqlServerIdentifier(fields[index].name)+direction)
		sorted[index] = true
	}
	for index := range plan.columns {
		if !sorted[index] {
			order = append(order, "[cy_src]."+sqlServerIdentifier(fields[index].name)+" ASC")
		}
	}
	return order, nil
}

func (plan sqlServerSelect) bindTop(defaultLimit int, args []any) (string, []any, error) {
	if plan.top == nil {
		return fmt.Sprint(defaultLimit), args, nil
	}
	if *plan.top < 0 || *plan.top > sqlServerSelectMaxTop {
		return "", nil, errSQLServerUnsupportedSelect
	}
	return "@cy_top", append(args, sql.Named("cy_top", int64(min(*plan.top, defaultLimit)))), nil
}

type sqlServerRowLimit struct {
	prefix string
	suffix string
}

func (plan sqlServerSelect) bindRowLimit(maxRows int, order []string, args []any) (sqlServerRowLimit, []any, error) {
	if plan.page == nil {
		top, args, err := plan.bindTop(maxRows, args)
		if err != nil {
			return sqlServerRowLimit{}, nil, err
		}
		return sqlServerRowLimit{prefix: "TOP (" + top + ") "}, args, nil
	}
	offset, valid := sqlServerPageCount(plan.page.offset, 0)
	if !valid || plan.top != nil || len(order) == 0 {
		return sqlServerRowLimit{}, nil, errSQLServerUnsupportedSelect
	}
	fetch := int64(maxRows)
	if plan.page.fetch != nil {
		count, valid := sqlServerPageCount(plan.page.fetch, 1)
		if !valid {
			return sqlServerRowLimit{}, nil, errSQLServerUnsupportedSelect
		}
		fetch = min(fetch, count)
	}
	args = append(args, sql.Named("cy_offset", offset), sql.Named("cy_fetch", fetch))
	return sqlServerRowLimit{suffix: " OFFSET @cy_offset ROWS FETCH NEXT @cy_fetch ROWS ONLY"}, args, nil
}

func sqlServerPageCount(value any, minimum int64) (int64, bool) {
	count, integer := value.(int64)
	return count, integer && minimum <= count && count <= sqlServerSelectMaxPage
}

func sqlServerSelectColumns(plan sqlServerSelect, columns []sqlServerColumn) (map[string]sqlServerColumn, []string, error) {
	if !validSQLServerIdentifier(plan.item.Schema) || !validSQLServerIdentifier(plan.item.Name) {
		return nil, nil, errSQLServerUnsupportedSelect
	}
	known := make(map[string]sqlServerColumn, len(columns))
	var projected []string
	for _, column := range columns {
		if !column.readable || !validSQLServerIdentifier(column.name) || sqlServerProjection(column) == "" {
			if plan.star {
				return nil, nil, errSQLServerUnsupportedSelect
			}
			continue
		}
		if _, exists := known[column.name]; exists {
			return nil, nil, errSQLServerUnsupportedSelect
		}
		known[column.name] = column
		if plan.star {
			projected = append(projected, column.name)
		}
	}
	if len(plan.counts) != 0 {
		return known, nil, nil
	}
	if !plan.star {
		projected = plan.columns
	}
	if len(projected) == 0 {
		return nil, nil, errSQLServerUnsupportedSelect
	}
	seen := make(map[string]bool, len(projected))
	for _, name := range projected {
		if _, ok := known[name]; !ok || seen[name] {
			return nil, nil, errSQLServerUnsupportedSelect
		}
		seen[name] = true
	}
	return known, projected, nil
}

func sqlServerSelectClauses(plan sqlServerSelect, known map[string]sqlServerColumn) (string, []string, []any, error) {
	var predicates, order []string
	var args []any
	for index, filter := range plan.filters {
		column, ok := known[filter.column]
		if !ok || !sqlServerSelectPredicateFits(column, filter) {
			return "", nil, nil, errSQLServerUnsupportedSelect
		}
		identifier := "[cy_src]." + sqlServerIdentifier(column.name)
		if filter.operator == sqlServerSelectIsNull || filter.operator == sqlServerSelectIsNotNull {
			predicates = append(predicates, identifier+" "+string(filter.operator))
			continue
		}
		switch values := filter.value.(type) {
		case sqlServerSelectList:
			var operands []string
			operands, args = bindSQLServerPredicateOperands(index, column, values, args)
			predicates = append(predicates, identifier+" "+string(filter.operator)+" ("+strings.Join(operands, ",")+")")
			continue
		case *sqlServerSelectRange:
			var operands []string
			operands, args = bindSQLServerPredicateOperands(index, column, values[:], args)
			predicates = append(predicates, identifier+" "+string(filter.operator)+" "+operands[0]+" AND "+operands[1])
			continue
		}
		if _, null := filter.value.(sqlServerSelectBoundNull); null {
			// WHERE only accepts true. Replacing UNKNOWN with false keeps the
			// same matching rows under AND and OR, without Boolean negation.
			predicates = append(predicates, "1=0")
			continue
		}
		operand, arg := sqlServerSelectOperand(fmt.Sprintf("term%d", index), column, filter.value)
		predicates = append(predicates, identifier+" "+string(filter.operator)+" "+operand)
		args = append(args, arg)
	}
	seen := make(map[string]bool, len(plan.sorts))
	for _, sort := range plan.sorts {
		column, ok := known[sort.Column]
		if !ok || seen[sort.Column] || column.typeID == 34 || column.typeID == 35 || column.typeID == 99 {
			return "", nil, nil, errSQLServerUnsupportedSelect
		}
		seen[sort.Column] = true
		direction := " ASC"
		if sort.Descending {
			direction = " DESC"
		}
		// A qualified column orders the original value, not a clipped alias.
		order = append(order, "[cy_src]."+sqlServerIdentifier(column.name)+direction)
	}
	where, err := sqlServerWhereSQL(plan.where, predicates)
	if err != nil {
		return "", nil, nil, err
	}
	return where, order, args, nil
}

func bindSQLServerPredicateOperands(index int, column sqlServerColumn, values []any, args []any) ([]string, []any) {
	operands := make([]string, 0, len(values))
	for position, value := range values {
		if _, null := value.(sqlServerSelectBoundNull); null {
			// Keep NULL inside IN and BETWEEN for SQL Server's three-valued logic.
			operands = append(operands, sqlServerSelectOperandSQL(column, "NULL", value))
			continue
		}
		operand, arg := sqlServerSelectOperand(fmt.Sprintf("term%d_%d", index, position), column, value)
		operands = append(operands, operand)
		args = append(args, arg)
	}
	return operands, args
}

func sqlServerSelectOperand(parameter string, column sqlServerColumn, value any) (string, sql.NamedArg) {
	switch operand := value.(type) {
	case float64:
		if column.typeID == 59 {
			value = float32(operand)
		}
	case sqlServerDecimalLiteral:
		value = string(operand)
	}
	return sqlServerSelectOperandSQL(column, "@"+parameter, value), sql.Named(parameter, value)
}

func sqlServerSelectOperandSQL(column sqlServerColumn, operand string, value any) string {
	switch column.typeID {
	case sqlServerTypeDate:
		return "CONVERT(date," + operand + ",23)"
	case sqlServerTypeDateTime2:
		return "CONVERT(datetime2(7)," + operand + ",126)"
	case sqlServerTypeUniqueIdentifier:
		return "CONVERT(uniqueidentifier," + operand + ")"
	case sqlServerTypeDecimal, sqlServerTypeNumeric:
		// Preserve native integer binding. Equality and membership also retain
		// their legacy ability to compare against out-of-range integers.
		if _, integer := value.(int64); !integer {
			return fmt.Sprintf("CONVERT(decimal(%d,%d),%s)", column.precision, column.scale, operand)
		}
	}
	return operand
}

func sqlServerWhereSQL(tokens []sqlServerWhereToken, predicates []string) (string, error) {
	if len(tokens) == 0 {
		return strings.Join(predicates, " AND "), nil
	}
	var where strings.Builder
	// The parser supplies only balanced tokens. Leaf order also fixes the
	// binding order; SQL Server applies AND-before-OR to the emitted syntax.
	for _, token := range tokens {
		switch token {
		case sqlServerWherePredicate:
			if len(predicates) == 0 {
				return "", errSQLServerUnsupportedSelect
			}
			where.WriteString(predicates[0])
			predicates = predicates[1:]
		case sqlServerWhereAnd:
			where.WriteString(" AND ")
		case sqlServerWhereOr:
			where.WriteString(" OR ")
		case sqlServerWhereOpen:
			where.WriteByte('(')
		case sqlServerWhereClose:
			where.WriteByte(')')
		default:
			return "", errSQLServerUnsupportedSelect
		}
	}
	if len(predicates) != 0 {
		return "", errSQLServerUnsupportedSelect
	}
	return where.String(), nil
}

func addSQLServerSelectClauses(statement, where string, order []string, pagination string) string {
	if where != "" {
		statement += " WHERE " + where
	}
	if len(order) != 0 {
		statement += " ORDER BY " + strings.Join(order, ",")
	}
	return statement + pagination + " OPTION (EXPAND VIEWS)"
}

func sqlServerSelectPredicateFits(column sqlServerColumn, filter sqlServerSelectFilter) bool {
	switch filter.operator {
	case sqlServerSelectIsNull, sqlServerSelectIsNotNull:
		return filter.value == nil
	case sqlServerSelectLess, sqlServerSelectLessEqual, sqlServerSelectGreater, sqlServerSelectGreaterEqual:
		return sqlServerOrderedLiteralFits(column, filter.value)
	case sqlServerSelectBetween, sqlServerSelectNotBetween:
		bounds, ok := filter.value.(*sqlServerSelectRange)
		return ok && bounds != nil && sqlServerRangeBoundFits(column, bounds[0]) && sqlServerRangeBoundFits(column, bounds[1])
	case sqlServerSelectEqual, sqlServerSelectNotEqual:
		return sqlServerSelectEqualityLiteralFits(column, filter.value)
	case sqlServerSelectIn, sqlServerSelectNotIn:
		list, ok := filter.value.(sqlServerSelectList)
		return ok && len(list) > 0 && len(list) <= sqlServerSelectListLimit && slices.IndexFunc(list, func(value any) bool {
			return !sqlServerSelectEqualityLiteralFits(column, value)
		}) == -1
	case sqlServerSelectLike, sqlServerSelectNotLike:
		return sqlServerSelectTextType(column.typeID) && filter.operator.acceptsValue(filter.value)
	}
	return false
}

func sqlServerOrderedIntegerType(typeID int) bool {
	return typeID == 52 || typeID == 56 || typeID == 127
}

func sqlServerOrderedLiteralFits(column sqlServerColumn, value any) bool {
	switch value := value.(type) {
	case int64:
		return sqlServerOrderedIntegerType(column.typeID) ||
			sqlServerSelectDecimalType(column.typeID) && sqlServerSelectDecimalLiteralFits(column, strconv.FormatInt(value, 10))
	case string:
		return sqlServerTemporalLiteralFits(column.typeID, value) || sqlServerSelectDecimalLiteralFits(column, value)
	case sqlServerDecimalLiteral:
		return sqlServerSelectDecimalLiteralFits(column, string(value))
	}
	return false
}

func sqlServerRangeBoundFits(column sqlServerColumn, value any) bool {
	if _, null := value.(sqlServerSelectBoundNull); null {
		return sqlServerOrderedIntegerType(column.typeID) || column.typeID == sqlServerTypeDate || column.typeID == sqlServerTypeDateTime2 ||
			validSQLServerSelectDecimalColumn(column)
	}
	return sqlServerOrderedLiteralFits(column, value)
}

func sqlServerSelectEqualityLiteralFits(column sqlServerColumn, value any) bool {
	typeID := column.typeID
	switch value := value.(type) {
	case sqlServerSelectBoundNull:
		return !sqlServerSelectDecimalType(typeID) || validSQLServerSelectDecimalColumn(column)
	case bool:
		return typeID == 104
	case float64:
		return !math.IsNaN(value) && !math.IsInf(value, 0) && (typeID == 62 || typeID == 59 && math.Abs(value) <= math.MaxFloat32)
	case int64:
		switch typeID {
		case 48, 52, 56, 60, 104, sqlServerTypeDecimal, sqlServerTypeNumeric, 122, 127:
			return true
		}
	case sqlServerDecimalLiteral:
		return sqlServerSelectDecimalLiteralFits(column, string(value))
	case string:
		switch typeID {
		case sqlServerTypeUniqueIdentifier:
			// SQL Server silently truncates overlong character inputs to a GUID.
			return len(value) == 36 && canonicalNativeDataUUID(strings.ToLower(value))
		case sqlServerTypeDecimal, sqlServerTypeNumeric:
			return sqlServerSelectDecimalLiteralFits(column, value)
		default:
			return sqlServerSelectTextType(typeID) || sqlServerTemporalLiteralFits(typeID, value)
		}
	}
	return false
}

const (
	sqlServerTypeUniqueIdentifier = 36
	sqlServerTypeDate             = 40
	sqlServerTypeDateTime2        = 42
	sqlServerTypeDecimal          = 106
	sqlServerTypeNumeric          = 108
)

func sqlServerSelectDecimalType(typeID int) bool {
	return typeID == sqlServerTypeDecimal || typeID == sqlServerTypeNumeric
}

func validSQLServerSelectDecimalColumn(column sqlServerColumn) bool {
	return sqlServerSelectDecimalType(column.typeID) && column.precision >= 1 && column.precision <= sqlServerEditDecimalMaxPrecision &&
		column.scale >= 0 && column.scale <= column.precision
}

func sqlServerSelectDecimalLiteralFits(column sqlServerColumn, value string) bool {
	if !validSQLServerSelectDecimalColumn(column) {
		return false
	}
	whole, fraction, valid := sqlServerEditDecimalShape(value)
	return valid && whole <= column.precision-column.scale && fraction <= column.scale
}

func sqlServerTemporalLiteralFits(typeID int, value string) bool {
	return (typeID == sqlServerTypeDate || typeID == sqlServerTypeDateTime2) && sqlServerTemporalLiteralType(value) == typeID
}

func sqlServerTemporalLiteralType(value string) int {
	const dateLayout = "2006-01-02"
	const dateTimeLayout = "2006-01-02T15:04:05"
	layout, typeID := dateLayout, sqlServerTypeDate
	if len(value) != len(dateLayout) {
		layout, typeID = dateTimeLayout, sqlServerTypeDateTime2
		if len(value) != len(layout) {
			if len(value) < len(layout)+2 || len(value) > len(layout)+8 || value[len(layout)] != '.' {
				return 0
			}
			for _, digit := range value[len(layout)+1:] {
				if digit < '0' || digit > '9' {
					return 0
				}
			}
		}
	}
	base := value[:len(layout)]
	parsed, err := time.Parse(layout, base)
	if err != nil || parsed.Year() == 0 || parsed.Format(layout) != base {
		return 0
	}
	return typeID
}

func sqlServerSelectTextType(typeID int) bool {
	return typeID == 167 || typeID == 175 || typeID == 231 || typeID == 239
}
