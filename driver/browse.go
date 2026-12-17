package main

import (
	"cmp"
	"context"
	"database/sql"
	"errors"
	"fmt"
	"math"
	"slices"
	"strconv"
	"strings"
)

const dataFilterLimit = 5
const dataSortLimit = 5
const dataFilterTermLimit = 256

var errDataFilterLimit = errors.New("Use up to five row filters.")

type filter struct {
	Column   string `json:"column"`
	Operator string `json:"operator,omitempty"`
	Term     string `json:"term,omitempty"`
}

type dataSort struct {
	Column    string `json:"column"`
	Direction string `json:"direction"`
}

func browse(ctx context.Context, db *sql.DB, req request) (*grid, error) {
	if req.Page < 0 || req.Page > maxBrowsePage {
		return nil, errors.New("Page number is out of range.")
	}
	tx, err := db.BeginTx(ctx, &sql.TxOptions{ReadOnly: true})
	if err != nil {
		return nil, err
	}
	defer tx.Rollback()
	if req.Operation == "open-object" {
		if err := requireVisibleCatalogObject(ctx, tx, req.Source.Engine, req.Object); err != nil {
			return nil, err
		}
	}
	statement, args, err := dataQuery(ctx, tx, req, nil)
	if err != nil {
		return nil, err
	}
	statement += fmt.Sprintf(" LIMIT %d OFFSET %d", pageSize+1, req.Page*pageSize)
	return readEngineGrid(ctx, tx, req.Source.Engine, pageSize, statement, args...)
}

func dataQuery(ctx context.Context, db queryer, req request, projection []string) (string, []any, error) {
	if len(req.Filters) > dataFilterLimit {
		return "", nil, errDataFilterLimit
	}
	if len(req.Sorts) > dataSortLimit {
		return "", nil, fmt.Errorf("Use up to %d sort columns.", dataSortLimit)
	}
	engine := req.Source.Engine
	fields, known, err := dataColumns(ctx, db, engine, req.Object)
	if err != nil {
		return "", nil, err
	}
	ordering, err := dataOrdering(engine, fields, known, req.Sorts)
	if err != nil {
		return "", nil, err
	}
	binds := &dataBindings{engine: engine}
	where, err := dataPredicateSQL(known, req.Filters, binds)
	if err != nil {
		return "", nil, err
	}
	if req.browseSearch != "" {
		matches := make([]string, 0, len(fields))
		for _, field := range fields {
			if field.invisible {
				continue
			}
			matches = append(matches, textFilter(quote(engine, field.Name), "contains", req.browseSearch, binds))
		}
		if len(matches) == 0 {
			return "", nil, errors.New("The relation has no searchable columns.")
		}
		if where == "" {
			where = " WHERE "
		} else {
			where += " AND "
		}
		where += "(" + strings.Join(matches, " OR ") + ")"
	}
	selection := "*"
	if projection != nil {
		names := make([]string, len(projection))
		for i, name := range projection {
			names[i] = quote(engine, name)
		}
		selection = strings.Join(names, ", ")
	}
	return "SELECT " + selection + " FROM " + qualified(engine, req.Object) + where + ordering, binds.args, nil
}

func countRows(ctx context.Context, db *sql.DB, req request) (*int64, error) {
	if len(req.Filters) > dataFilterLimit {
		return nil, errDataFilterLimit
	}
	ctx, cancel := context.WithTimeout(ctx, operationTimeout("count-rows"))
	defer cancel()
	tx, err := db.BeginTx(ctx, &sql.TxOptions{ReadOnly: true})
	if err != nil {
		return nil, err
	}
	defer tx.Rollback()
	engine := req.Source.Engine
	if err := requireVisibleCatalogObject(ctx, tx, engine, req.Object); err != nil {
		return nil, err
	}
	table := qualified(engine, req.Object)
	if engine == "mysql" {
		// INFORMATION_SCHEMA also lists tables visible through column grants.
		// Require the same projection privilege as the data grid.
		rows, err := tx.QueryContext(ctx, "SELECT * FROM "+table+" LIMIT 0")
		if err != nil {
			return nil, err
		}
		if err := rows.Close(); err != nil {
			return nil, err
		}
	}
	var known map[string]column
	if len(req.Filters) != 0 {
		_, known, err = dataColumns(ctx, tx, engine, req.Object)
		if err != nil {
			return nil, err
		}
	}
	where, args, err := dataPredicate(engine, known, req.Filters)
	if err != nil {
		return nil, err
	}
	var count int64
	if err := tx.QueryRowContext(ctx, "SELECT COUNT(*) FROM "+table+where, args...).Scan(&count); err != nil {
		return nil, err
	}
	return &count, nil
}

func dataColumns(ctx context.Context, db queryer, engine string, item object) ([]column, map[string]column, error) {
	fields, err := listColumns(ctx, db, engine, item)
	if err != nil {
		return nil, nil, err
	}
	known := make(map[string]column, len(fields))
	for _, field := range fields {
		known[field.Name] = field
	}
	return fields, known, nil
}

func dataPredicate(engine string, known map[string]column, filters []filter) (string, []any, error) {
	binds := &dataBindings{engine: engine}
	where, err := dataPredicateSQL(known, filters, binds)
	if err != nil {
		return "", nil, err
	}
	return where, binds.args, nil
}

func dataPredicateSQL(known map[string]column, filters []filter, binds *dataBindings) (string, error) {
	clauses := make([]string, 0, len(filters))
	for index, filter := range filters {
		field, ok := known[filter.Column]
		if !ok || len(filter.Term) > dataFilterTermLimit {
			return "", fmt.Errorf("Filter %d: choose a column and use a value of up to %d bytes.", index+1, dataFilterTermLimit)
		}
		if strings.IndexByte(filter.Term, 0) >= 0 {
			return "", fmt.Errorf("Filter %d: remove NUL bytes from the search value.", index+1)
		}
		clause, err := filterClause(field, filter, binds)
		if err == nil {
			err = binds.literalError
		}
		if err != nil {
			return "", fmt.Errorf("Filter %d: %w", index+1, err)
		}
		clauses = append(clauses, clause)
	}
	where := ""
	if len(clauses) != 0 {
		where = " WHERE " + strings.Join(clauses, " AND ")
	}
	return where, nil
}

func dataOrdering(engine string, fields []column, known map[string]column, sorts []dataSort) (string, error) {
	chosen := make(map[string]bool, len(sorts))
	ordering := make([]string, 0, len(sorts))
	for _, sort := range sorts {
		if _, ok := known[sort.Column]; !ok {
			return "", errors.New("Choose an existing column to sort.")
		}
		if chosen[sort.Column] {
			return "", errors.New("Use each sort column at most once.")
		}
		direction := ""
		switch sort.Direction {
		case "asc":
			direction = " ASC"
		case "desc":
			direction = " DESC"
		default:
			return "", errors.New("Choose ascending or descending sort order.")
		}
		chosen[sort.Column] = true
		ordering = append(ordering, quote(engine, sort.Column)+direction)
	}
	keys := make([]column, 0)
	for _, field := range fields {
		if field.Primary > 0 && !chosen[field.Name] {
			keys = append(keys, field)
		}
	}
	slices.SortFunc(keys, func(a, b column) int { return cmp.Compare(a.Primary, b.Primary) })
	for _, field := range keys {
		ordering = append(ordering, quote(engine, field.Name))
	}
	if len(ordering) == 0 {
		return "", nil
	}
	return " ORDER BY " + strings.Join(ordering, ", "), nil
}

type dataBindings struct {
	engine       string
	args         []any
	literal      func(any) (string, error)
	literalError error
}

func (binds *dataBindings) add(arg any) string {
	if binds.literal != nil {
		if binds.literalError != nil {
			return ""
		}
		var text string
		text, binds.literalError = binds.literal(arg)
		return text
	}
	binds.args = append(binds.args, arg)
	if binds.engine == "postgres" {
		return "$" + strconv.Itoa(len(binds.args))
	}
	return "?"
}

func filterClause(field column, filter filter, binds *dataBindings) (string, error) {
	identifier := quote(binds.engine, field.Name)
	switch filter.Operator {
	case "is_null", "is_not_null":
		if filter.Term != "" {
			return "", errors.New("Null checks do not take a search value.")
		}
		if filter.Operator == "is_null" {
			return identifier + " IS NULL", nil
		}
		return identifier + " IS NOT NULL", nil
	case "", "contains", "starts_with", "ends_with":
		if filter.Term == "" {
			return "", errors.New("Enter a search value.")
		}
		return textFilter(identifier, filter.Operator, filter.Term, binds), nil
	}
	op, ok := dataComparisonOperators[filter.Operator]
	if !ok {
		return "", errors.New("Choose a supported filter operator.")
	}
	if filter.Term == "" && filter.Operator != "equals" && filter.Operator != "not_equals" {
		return "", errors.New("Enter a search value.")
	}
	term, err := comparisonParameter(field, filter.Term, binds)
	if err != nil {
		return "", err
	}
	return identifier + op + term, nil
}

var dataComparisonOperators = map[string]string{
	"equals":           " = ",
	"not_equals":       " <> ",
	"greater_than":     " > ",
	"greater_or_equal": " >= ",
	"less_than":        " < ",
	"less_or_equal":    " <= ",
}

func textFilter(identifier, operator, term string, binds *dataBindings) string {
	text := "lower(CAST(" + identifier + " AS TEXT))"
	if binds.engine == "mysql" {
		text = "lower(CAST(" + identifier + " AS CHAR))"
	}
	input := "lower(" + binds.add(term) + ")"
	if operator == "ends_with" {
		repeat := "lower(" + binds.add(term) + ")"
		if binds.engine == "sqlite" {
			return fmt.Sprintf("substr(%s,-length(%s))=%s", text, input, repeat)
		}
		return fmt.Sprintf("right(%s,char_length(%s))=%s", text, input, repeat)
	}
	comparison := ">0"
	if operator == "starts_with" {
		comparison = "=1"
	}
	switch binds.engine {
	case "postgres":
		return fmt.Sprintf("strpos(%s,%s)%s", text, input, comparison)
	case "mysql":
		return fmt.Sprintf("locate(%s,%s)%s", input, text, comparison)
	default:
		return fmt.Sprintf("instr(%s,%s)%s", text, input, comparison)
	}
}

func comparisonParameter(field column, term string, binds *dataBindings) (string, error) {
	switch binds.engine {
	case "postgres":
		if binds.literal != nil && (field.ComparisonType == "" || !safeSelectDraftFragment(field.ComparisonType)) {
			return "", errors.New("The comparison type cannot be represented safely in a SELECT draft.")
		}
		// The catalog formats the type as SQL. Ignoring its column modifier
		// avoids truncating a varchar comparison or rounding a numeric search.
		return fmt.Sprintf("CAST(%s::text AS %s)", binds.add(term), field.ComparisonType), nil
	case "mysql":
		return mysqlComparisonParameter(field.Type, term, binds)
	default:
		input, err := sqliteComparisonValue(field.Type, term)
		if err != nil {
			return "", err
		}
		return binds.add(input), nil
	}
}

func mysqlComparisonParameter(dataType, term string, binds *dataBindings) (string, error) {
	dataType = strings.ToLower(dataType)
	base, _, _ := strings.Cut(dataType, "(")
	base, _, _ = strings.Cut(base, " ")
	number := strings.TrimSpace(term)
	switch base {
	case "decimal", "numeric", "dec", "fixed":
		scaleLimit := 30
		if _, dimensions, ok := strings.Cut(dataType, ","); ok {
			scale, _, _ := strings.Cut(dimensions, ")")
			if declared, err := strconv.Atoi(scale); err == nil && declared > scaleLimit && declared <= 38 {
				scaleLimit = declared // MariaDB supports wider scales than Oracle MySQL.
			}
		}
		return mysqlDecimalParameter(number, scaleLimit, binds)
	case "tinyint", "smallint", "mediumint", "int", "integer", "bigint", "bit", "year":
		return integerParameter(number, base == "bit" || strings.Contains(dataType, " unsigned"), binds)
	case "float", "double", "real":
		input, err := finiteNumber(number)
		if err != nil {
			return "", err
		}
		return binds.add(input), nil
	case "date":
		return "CAST(" + binds.add(term) + " AS DATE)", nil
	case "datetime", "timestamp":
		return "CAST(" + binds.add(term) + " AS DATETIME(6))", nil
	case "time":
		return "CAST(" + binds.add(term) + " AS TIME(6))", nil
	default:
		return binds.add(term), nil
	}
}

func mysqlDecimalParameter(term string, maxScale int, binds *dataBindings) (string, error) {
	digits := term
	if strings.HasPrefix(digits, "+") || strings.HasPrefix(digits, "-") {
		digits = digits[1:]
	}
	whole, fraction, _ := strings.Cut(digits, ".")
	scale := len(strings.TrimRight(fraction, "0"))
	precision := len(strings.TrimLeft(whole, "0")) + scale
	if len(whole)+len(fraction) == 0 || !asciiDigits(whole) || !asciiDigits(fraction) || scale > maxScale || precision > 65 {
		return "", errors.New("Enter a decimal value within the database precision and scale limits.")
	}
	// Use the search value's own scale. Casting to the column's scale can
	// round a range boundary or make an unequal value compare as equal.
	return fmt.Sprintf("CAST(%s AS DECIMAL(65,%d))", binds.add(term), scale), nil
}

func asciiDigits(text string) bool {
	for _, digit := range text {
		if digit < '0' || digit > '9' {
			return false
		}
	}
	return true
}

func integerParameter(term string, unsigned bool, binds *dataBindings) (string, error) {
	if unsigned {
		input, err := strconv.ParseUint(strings.TrimPrefix(term, "+"), 10, 64)
		if err != nil {
			return "", errors.New("Enter a valid unsigned integer.")
		}
		return binds.add(input), nil
	}
	input, err := strconv.ParseInt(term, 10, 64)
	if err != nil {
		return "", errors.New("Enter a valid integer.")
	}
	return binds.add(input), nil
}

func finiteNumber(term string) (float64, error) {
	if strings.ContainsAny(term, "_xXpP") {
		return 0, errors.New("Enter a valid finite number.")
	}
	input, err := strconv.ParseFloat(term, 64)
	if err != nil || math.IsNaN(input) || math.IsInf(input, 0) {
		return 0, errors.New("Enter a valid finite number.")
	}
	return input, nil
}

func sqliteComparisonValue(dataType, term string) (any, error) {
	base, _, _ := strings.Cut(strings.ToUpper(dataType), "(")
	number := strings.TrimSpace(term)
	switch strings.TrimSpace(base) {
	case "INT", "INTEGER", "TINYINT", "SMALLINT", "MEDIUMINT", "BIGINT", "UNSIGNED BIG INT", "INT2", "INT8":
		input, err := strconv.ParseInt(number, 10, 64)
		if err != nil {
			return nil, errors.New("Enter a valid integer.")
		}
		return input, nil
	case "BOOL", "BOOLEAN":
		switch strings.ToLower(number) {
		case "1", "true":
			return true, nil
		case "0", "false":
			return false, nil
		default:
			return nil, errors.New("Enter true, false, 1 or 0.")
		}
	case "REAL", "DOUBLE", "DOUBLE PRECISION", "FLOAT", "NUMERIC", "DECIMAL":
		if input, err := strconv.ParseInt(number, 10, 64); err == nil {
			return input, nil
		}
		return finiteNumber(number)
	default:
		return term, nil
	}
}
