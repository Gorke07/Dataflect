package main

import (
	"errors"
	"slices"
	"strconv"
	"strings"
	"unicode/utf8"
)

// The SQL Server editor supports a deliberately small grammar. This parser
// produces only typed syntax, identifiers and values; it never returns raw SQL.
var errSQLServerUnsupportedSelect = errors.New("Use one SELECT from a schema-qualified table, with optional TOP, WHERE comparisons, LIKE or NULL tests, and ORDER BY.")

const (
	sqlServerSelectInputBytes = 32 * 1024
	sqlServerSelectTextBytes  = 4096
	sqlServerSelectMaxTop     = 100_000
	sqlServerSelectMaxPage    = 100_000
	sqlServerLikeMaxCodeUnits = 4_000
	sqlServerWhereMaxDepth    = 8
	sqlServerSelectListLimit  = 16
	sqlServerSelectCountLimit = 16
	sqlServerSelectGroupLimit = 3
)

type sqlServerSelect struct {
	item    object
	top     *int
	star    bool
	columns []string
	counts  []sqlServerCount
	filters []sqlServerSelectFilter
	where   []sqlServerWhereToken // nil for an ungrouped conjunction
	sorts   []remoteBrowseSort
	page    *sqlServerSelectPage
}

type sqlServerSelectPage struct {
	offset any // int64 or sqlServerSelectParameter
	fetch  any // nil when FETCH is omitted
}

type sqlServerCountKind string

const (
	sqlServerCountRows    sqlServerCountKind = "COUNT"
	sqlServerCountRowsBig sqlServerCountKind = "COUNT_BIG"
)

type sqlServerCount struct {
	kind     sqlServerCountKind
	column   string // empty means COUNT(*)
	name     string
	distinct bool
}

type sqlServerWhereToken uint8

const (
	sqlServerWherePredicate sqlServerWhereToken = iota
	sqlServerWhereAnd
	sqlServerWhereOr
	sqlServerWhereOpen
	sqlServerWhereClose
)

type sqlServerSelectFilter struct {
	column   string
	operator sqlServerSelectOperator
	value    any // scalar, membership list, range bounds, or nil for IS NULL / IS NOT NULL
}

type sqlServerSelectOperator string

type sqlServerSelectParameter string

type sqlServerDecimalLiteral string

type sqlServerSelectList []any

type sqlServerSelectRange [2]any

// Distinguishes a SQL NULL operand from the absence of an operand in IS NULL.
type sqlServerSelectBoundNull struct{}

const (
	sqlServerSelectEqual        sqlServerSelectOperator = "="
	sqlServerSelectNotEqual     sqlServerSelectOperator = "<>"
	sqlServerSelectLess         sqlServerSelectOperator = "<"
	sqlServerSelectLessEqual    sqlServerSelectOperator = "<="
	sqlServerSelectGreater      sqlServerSelectOperator = ">"
	sqlServerSelectGreaterEqual sqlServerSelectOperator = ">="
	sqlServerSelectLike         sqlServerSelectOperator = "LIKE"
	sqlServerSelectNotLike      sqlServerSelectOperator = "NOT LIKE"
	sqlServerSelectIn           sqlServerSelectOperator = "IN"
	sqlServerSelectNotIn        sqlServerSelectOperator = "NOT IN"
	sqlServerSelectBetween      sqlServerSelectOperator = "BETWEEN"
	sqlServerSelectNotBetween   sqlServerSelectOperator = "NOT BETWEEN"
	sqlServerSelectIsNull       sqlServerSelectOperator = "IS NULL"
	sqlServerSelectIsNotNull    sqlServerSelectOperator = "IS NOT NULL"
)

func parseSQLServerSelect(input string) (sqlServerSelect, error) {
	var plan sqlServerSelect
	if len(input) > sqlServerSelectInputBytes || !utf8.ValidString(input) || strings.ContainsRune(input, 0) {
		return plan, errSQLServerUnsupportedSelect
	}
	parser := sqlServerSelectParser{rest: input}
	if !parser.keyword("SELECT") {
		return plan, errSQLServerUnsupportedSelect
	}
	if parser.keyword("TOP") {
		top, ok := parser.top()
		if !ok {
			return sqlServerSelect{}, errSQLServerUnsupportedSelect
		}
		plan.top = &top
	}
	if kind := parser.countStart(); kind != "" {
		var ok bool
		plan.counts, ok = parser.countProjection(kind, nil)
		if !ok {
			return sqlServerSelect{}, errSQLServerUnsupportedSelect
		}
	} else if plan.star = parser.symbol('*'); !plan.star {
		unique := make(map[string]bool)
		for {
			column, star := parser.column(len(plan.columns) == 0)
			if star {
				plan.star = true
				break
			}
			if column == "" || unique[column] || len(plan.columns) == columnLimit {
				return sqlServerSelect{}, errSQLServerUnsupportedSelect
			}
			unique[column] = true
			plan.columns = append(plan.columns, column)
			if !parser.symbol(',') {
				break
			}
			if kind := parser.countStart(); kind != "" {
				if !validSQLServerGroupKeys(plan.columns) {
					return sqlServerSelect{}, errSQLServerUnsupportedSelect
				}
				var ok bool
				plan.counts, ok = parser.countProjection(kind, plan.columns)
				if !ok {
					return sqlServerSelect{}, errSQLServerUnsupportedSelect
				}
				break
			}
		}
	}
	if !parser.keyword("FROM") {
		return sqlServerSelect{}, errSQLServerUnsupportedSelect
	}
	plan.item.Schema = parser.identifier()
	if plan.item.Schema == "" || !parser.symbol('.') {
		return sqlServerSelect{}, errSQLServerUnsupportedSelect
	}
	plan.item.Name = parser.identifier()
	// SQL Server's local/global temporary names have special lookup semantics.
	if plan.item.Name == "" || strings.HasPrefix(plan.item.Name, "#") {
		return sqlServerSelect{}, errSQLServerUnsupportedSelect
	}
	var alias string
	if parser.keyword("AS") {
		alias = parser.identifier()
		if alias == "" {
			return sqlServerSelect{}, errSQLServerUnsupportedSelect
		}
	}
	if parser.keyword("WHERE") {
		if !parser.where(&plan, 0) {
			return sqlServerSelect{}, errSQLServerUnsupportedSelect
		}
		if !slices.Contains(plan.where, sqlServerWhereOr) && !slices.Contains(plan.where, sqlServerWhereOpen) {
			plan.where = nil
		}
	}
	grouped := len(plan.counts) != 0 && len(plan.columns) != 0
	if parser.keyword("GROUP") {
		if !grouped || !parser.keyword("BY") || !parser.groupKeys(plan.columns) {
			return sqlServerSelect{}, errSQLServerUnsupportedSelect
		}
	} else if grouped {
		return sqlServerSelect{}, errSQLServerUnsupportedSelect
	}
	if parser.keyword("ORDER") {
		if len(plan.counts) != 0 && !grouped || !parser.keyword("BY") {
			return sqlServerSelect{}, errSQLServerUnsupportedSelect
		}
		sorts, ok := parser.sorts(grouped)
		if !ok {
			return sqlServerSelect{}, errSQLServerUnsupportedSelect
		}
		if grouped {
			for _, sort := range sorts {
				if !slices.Contains(plan.columns, sort.Column) &&
					!slices.ContainsFunc(plan.counts, func(count sqlServerCount) bool { return count.name == sort.Column }) {
					return sqlServerSelect{}, errSQLServerUnsupportedSelect
				}
			}
		}
		plan.sorts = sorts
		if parser.keyword("OFFSET") {
			if plan.top != nil {
				return sqlServerSelect{}, errSQLServerUnsupportedSelect
			}
			plan.page = parser.pagination()
			if plan.page == nil {
				return sqlServerSelect{}, errSQLServerUnsupportedSelect
			}
		}
	}
	parser.symbol(';')
	parser.space()
	if parser.rest != "" || parser.qualifier != "" && parser.qualifier != alias {
		return sqlServerSelect{}, errSQLServerUnsupportedSelect
	}
	return plan, nil
}

type sqlServerSelectParser struct {
	rest      string
	qualifier string
}

func (p *sqlServerSelectParser) countStart() sqlServerCountKind {
	before := p.rest
	var kind sqlServerCountKind
	switch {
	case p.keyword(string(sqlServerCountRows)):
		kind = sqlServerCountRows
	case p.keyword(string(sqlServerCountRowsBig)):
		kind = sqlServerCountRowsBig
	}
	if kind != "" && p.symbol('(') {
		return kind
	}
	p.rest = before
	return ""
}

func (p *sqlServerSelectParser) countProjection(kind sqlServerCountKind, keys []string) ([]sqlServerCount, bool) {
	var counts []sqlServerCount
	for kind != "" && len(counts) < sqlServerSelectCountLimit {
		count := sqlServerCount{kind: kind, name: strings.ToLower(string(kind))}
		count.distinct = p.keyword("DISTINCT")
		if count.distinct || !p.symbol('*') {
			count.column, _ = p.column(false)
			if count.column == "" {
				return nil, false
			}
		}
		if !p.symbol(')') {
			return nil, false
		}
		if p.keyword("AS") {
			count.name = p.identifier()
		}
		if !validSQLServerCountName(count.name, keys, counts) {
			return nil, false
		}
		counts = append(counts, count)
		if !p.symbol(',') {
			return counts, true
		}
		kind = p.countStart()
	}
	return nil, false
}

func validSQLServerCountName(name string, keys []string, counts []sqlServerCount) bool {
	return validSQLServerIdentifier(name) && !strings.EqualFold(name, sqlServerExportSentinel) &&
		!slices.ContainsFunc(keys, func(key string) bool { return strings.EqualFold(key, name) }) &&
		!slices.ContainsFunc(counts, func(count sqlServerCount) bool { return strings.EqualFold(count.name, name) })
}

func validSQLServerGroupKeys(keys []string) bool {
	if len(keys) == 0 || len(keys) > sqlServerSelectGroupLimit {
		return false
	}
	for index, key := range keys {
		if !validSQLServerCountName(key, keys[:index], nil) {
			return false
		}
	}
	return true
}

func (p *sqlServerSelectParser) groupKeys(selected []string) bool {
	var seen []string
	for range selected {
		name, _ := p.column(false)
		if !slices.Contains(selected, name) || slices.Contains(seen, name) {
			return false
		}
		seen = append(seen, name)
		if !p.symbol(',') {
			return len(seen) == len(selected)
		}
	}
	return false
}

// Qualifiers all refer to the same explicit FROM alias. Projection is
// parsed before FROM, so parseSQLServerSelect checks the name at the end.
// The returned column excludes the qualifier and is verified against metadata.
func (p *sqlServerSelectParser) column(allowStar bool) (string, bool) {
	name := p.identifier()
	if name == "" || !p.symbol('.') {
		return name, false
	}
	if p.qualifier != "" && p.qualifier != name {
		return "", false
	}
	p.qualifier = name
	if allowStar && p.symbol('*') {
		return "", true
	}
	return p.identifier(), false
}

func (p *sqlServerSelectParser) top() (int, bool) {
	parenthesized := p.symbol('(')
	value, ok := p.rowCountLiteral(sqlServerSelectMaxTop)
	if !ok || parenthesized && !p.symbol(')') {
		return 0, false
	}
	return value, true
}

func (p *sqlServerSelectParser) rowCountLiteral(maximum int) (int, bool) {
	p.space()
	end := 0
	for end < len(p.rest) && sqlServerSelectDigit(p.rest[end]) {
		end++
	}
	if end == 0 || end > 6 || end < len(p.rest) && sqlServerSelectIdentifierPart(p.rest[end]) {
		return 0, false
	}
	value, err := strconv.Atoi(p.rest[:end])
	if err != nil || value > maximum {
		return 0, false
	}
	p.rest = p.rest[end:]
	return value, true
}

func (p *sqlServerSelectParser) pagination() *sqlServerSelectPage {
	offset, ok := p.pageValue(0)
	if !ok || !p.rowKeyword() {
		return nil
	}
	page := &sqlServerSelectPage{offset: offset}
	if p.keyword("FETCH") {
		if !p.keyword("NEXT") && !p.keyword("FIRST") {
			return nil
		}
		page.fetch, ok = p.pageValue(1)
		if !ok || !p.rowKeyword() || !p.keyword("ONLY") {
			return nil
		}
	}
	return page
}

func (p *sqlServerSelectParser) rowKeyword() bool {
	return p.keyword("ROW") || p.keyword("ROWS")
}

func (p *sqlServerSelectParser) pageValue(minimum int) (any, bool) {
	p.space()
	if strings.HasPrefix(p.rest, "{{") {
		return p.parameter()
	}
	value, ok := p.rowCountLiteral(sqlServerSelectMaxPage)
	return int64(value), ok && value >= minimum
}

func (p *sqlServerSelectParser) where(plan *sqlServerSelect, depth int) bool {
	for {
		if p.symbol('(') {
			if depth == sqlServerWhereMaxDepth {
				return false
			}
			plan.where = append(plan.where, sqlServerWhereOpen)
			if !p.where(plan, depth+1) || !p.symbol(')') {
				return false
			}
			plan.where = append(plan.where, sqlServerWhereClose)
		} else {
			if len(plan.filters) == dataFilterLimit {
				return false
			}
			filter, ok := p.filter()
			if !ok {
				return false
			}
			plan.filters = append(plan.filters, filter)
			plan.where = append(plan.where, sqlServerWherePredicate)
		}
		switch {
		case p.keyword("AND"):
			plan.where = append(plan.where, sqlServerWhereAnd)
		case p.keyword("OR"):
			plan.where = append(plan.where, sqlServerWhereOr)
		default:
			return true
		}
	}
}

func (p *sqlServerSelectParser) filter() (sqlServerSelectFilter, bool) {
	column, _ := p.column(false)
	if column == "" {
		return sqlServerSelectFilter{}, false
	}
	filter := sqlServerSelectFilter{column: column, operator: p.operator()}
	switch filter.operator {
	case sqlServerSelectEqual, sqlServerSelectNotEqual, sqlServerSelectLess, sqlServerSelectLessEqual, sqlServerSelectGreater, sqlServerSelectGreaterEqual,
		sqlServerSelectLike, sqlServerSelectNotLike:
		value, ok := p.operand()
		if !ok {
			return sqlServerSelectFilter{}, false
		}
		if _, parameter := value.(sqlServerSelectParameter); !parameter && !filter.operator.acceptsValue(value) {
			return sqlServerSelectFilter{}, false
		}
		filter.value = value
	case sqlServerSelectIn, sqlServerSelectNotIn:
		list, ok := p.membershipList()
		if !ok {
			return sqlServerSelectFilter{}, false
		}
		filter.value = list
	case sqlServerSelectBetween, sqlServerSelectNotBetween:
		bounds, ok := p.rangeBounds(filter.operator)
		if !ok {
			return sqlServerSelectFilter{}, false
		}
		filter.value = &bounds
	case sqlServerSelectIsNull, sqlServerSelectIsNotNull:
	default:
		return sqlServerSelectFilter{}, false
	}
	return filter, true
}

func (p *sqlServerSelectParser) membershipList() (sqlServerSelectList, bool) {
	if !p.symbol('(') {
		return nil, false
	}
	var list sqlServerSelectList
	for len(list) < sqlServerSelectListLimit {
		value, ok := p.nullableOperand()
		if !ok {
			return nil, false
		}
		list = append(list, value)
		if p.symbol(')') {
			return list, true
		}
		if !p.symbol(',') {
			break
		}
	}
	return nil, false
}

func (p *sqlServerSelectParser) rangeBounds(operator sqlServerSelectOperator) (sqlServerSelectRange, bool) {
	var bounds sqlServerSelectRange
	for index := range bounds {
		if index != 0 && !p.keyword("AND") {
			return sqlServerSelectRange{}, false
		}
		bound, ok := p.nullableOperand()
		if _, parameter := bound.(sqlServerSelectParameter); !ok || !parameter && !operator.acceptsValue(bound) {
			return sqlServerSelectRange{}, false
		}
		bounds[index] = bound
	}
	return bounds, true
}

func (p *sqlServerSelectParser) nullableOperand() (any, bool) {
	if p.keyword("NULL") {
		return sqlServerSelectBoundNull{}, true
	}
	return p.operand()
}

func (op sqlServerSelectOperator) acceptsValue(value any) bool {
	switch op {
	case sqlServerSelectEqual, sqlServerSelectNotEqual, sqlServerSelectIn, sqlServerSelectNotIn:
		return true
	case sqlServerSelectBetween, sqlServerSelectNotBetween:
		if _, null := value.(sqlServerSelectBoundNull); null {
			return true
		}
		fallthrough
	case sqlServerSelectLess, sqlServerSelectLessEqual, sqlServerSelectGreater, sqlServerSelectGreaterEqual:
		switch value := value.(type) {
		case int64, sqlServerDecimalLiteral:
			return true
		case string:
			_, _, decimal := sqlServerEditDecimalShape(value)
			return decimal || sqlServerTemporalLiteralType(value) != 0
		}
	case sqlServerSelectLike, sqlServerSelectNotLike:
		switch pattern := value.(type) {
		case sqlServerSelectBoundNull:
			return true
		case string:
			return validSQLServerLikePattern(pattern)
		}
	}
	return false
}

func validSQLServerLikePattern(pattern string) bool {
	if len(pattern) > sqlServerSelectTextBytes || !utf8.ValidString(pattern) || strings.ContainsRune(pattern, 0) {
		return false
	}
	// The driver binds strings as nvarchar. SQL Server's 8,000-byte pattern
	// limit therefore counts supplementary characters as two UTF-16 code units.
	units := 0
	for _, character := range pattern {
		units++
		if character > '\uffff' {
			units++
		}
	}
	return units <= sqlServerLikeMaxCodeUnits
}

func (p *sqlServerSelectParser) operator() sqlServerSelectOperator {
	if p.keyword("IS") {
		negated := p.keyword("NOT")
		if !p.keyword("NULL") {
			return ""
		}
		if negated {
			return sqlServerSelectIsNotNull
		}
		return sqlServerSelectIsNull
	}
	if p.keyword("LIKE") {
		return sqlServerSelectLike
	}
	if p.keyword("IN") {
		return sqlServerSelectIn
	}
	if p.keyword("BETWEEN") {
		return sqlServerSelectBetween
	}
	if p.keyword("NOT") {
		if p.keyword("LIKE") {
			return sqlServerSelectNotLike
		}
		if p.keyword("IN") {
			return sqlServerSelectNotIn
		}
		if p.keyword("BETWEEN") {
			return sqlServerSelectNotBetween
		}
		return ""
	}
	if rest, ok := strings.CutPrefix(p.rest, "!="); ok {
		p.rest = rest
		return sqlServerSelectNotEqual
	}
	for _, operator := range [...]sqlServerSelectOperator{sqlServerSelectNotEqual, sqlServerSelectLessEqual, sqlServerSelectGreaterEqual, sqlServerSelectEqual, sqlServerSelectLess, sqlServerSelectGreater} {
		if rest, ok := strings.CutPrefix(p.rest, string(operator)); ok {
			p.rest = rest
			return operator
		}
	}
	return ""
}

func (p *sqlServerSelectParser) sorts(grouped bool) ([]remoteBrowseSort, bool) {
	var sorts []remoteBrowseSort
	unique := make(map[string]bool)
	for {
		var column string
		if grouped {
			column = p.identifier()
		} else {
			column, _ = p.column(false)
		}
		if column == "" || unique[column] || len(sorts) == dataSortLimit {
			return nil, false
		}
		unique[column] = true
		descending := p.keyword("DESC")
		if !descending {
			p.keyword("ASC")
		}
		sorts = append(sorts, remoteBrowseSort{Column: column, Descending: descending})
		if !p.symbol(',') {
			return sorts, true
		}
	}
}

func (p *sqlServerSelectParser) identifier() string {
	p.space()
	if len(p.rest) == 0 {
		return ""
	}
	if p.rest[0] == '[' {
		value, ok := p.quoted(']', 512)
		if ok && validSQLServerIdentifier(value) {
			return value
		}
		return ""
	}
	if !sqlServerSelectIdentifierStart(p.rest[0]) {
		return ""
	}
	end := 1
	for end < len(p.rest) && sqlServerSelectIdentifierPart(p.rest[end]) {
		end++
	}
	value := p.rest[:end]
	p.rest = p.rest[end:]
	if !validSQLServerIdentifier(value) {
		return ""
	}
	// Require brackets to disambiguate identifiers from grammar terminals.
	switch strings.ToUpper(value) {
	case "SELECT", "DISTINCT", "TOP", "PERCENT", "FROM", "AS", "WHERE", "AND", "OR", "IS", "NOT", "NULL", "LIKE", "IN", "GROUP", "ORDER", "BY", "ASC", "DESC", "INTO", "EXEC", "EXECUTE", "WITH":
		return ""
	default:
		return value
	}
}

func (p *sqlServerSelectParser) operand() (any, bool) {
	p.space()
	if len(p.rest) == 0 {
		return nil, false
	}
	if strings.HasPrefix(p.rest, "{{") {
		return p.parameter()
	}
	// Both spellings bind Unicode text. The user input is never a SQL literal
	// in the SQL sent to the server, so no database code-page loss is needed.
	if len(p.rest) >= 2 && (p.rest[0] == 'N' || p.rest[0] == 'n') && p.rest[1] == '\'' {
		p.rest = p.rest[1:]
	}
	if p.rest[0] == '\'' {
		return p.quoted('\'', sqlServerSelectTextBytes)
	}
	start := 0
	if p.rest[0] == '-' || p.rest[0] == '+' {
		start = 1
	}
	end := start
	for end < len(p.rest) && sqlServerSelectDigit(p.rest[end]) {
		end++
	}
	if end > start && end < len(p.rest) && p.rest[end] == '.' {
		end++
		for end < len(p.rest) && sqlServerSelectDigit(p.rest[end]) {
			end++
		}
		if _, _, ok := sqlServerEditDecimalShape(p.rest[:end]); !ok || end < len(p.rest) && sqlServerSelectIdentifierPart(p.rest[end]) {
			return nil, false
		}
		value := sqlServerDecimalLiteral(p.rest[:end])
		p.rest = p.rest[end:]
		return value, true
	}
	if end == start || end < len(p.rest) && sqlServerSelectIdentifierPart(p.rest[end]) {
		return nil, false
	}
	value, err := strconv.ParseInt(p.rest[:end], 10, 64)
	if err != nil {
		return nil, false
	}
	p.rest = p.rest[end:]
	return value, true
}

func (p *sqlServerSelectParser) parameter() (sqlServerSelectParameter, bool) {
	site, err := readQueryParameterSite(p.rest, 0)
	if err != nil {
		return "", false
	}
	p.rest = p.rest[site.end:]
	return sqlServerSelectParameter(site.name), true
}

func (p *sqlServerSelectParser) quoted(delimiter byte, maxBytes int) (string, bool) {
	p.rest = p.rest[1:]
	var value strings.Builder
	for {
		end := strings.IndexByte(p.rest, delimiter)
		if end < 0 || value.Len()+end > maxBytes {
			return "", false
		}
		value.WriteString(p.rest[:end])
		p.rest = p.rest[end+1:]
		if len(p.rest) == 0 || p.rest[0] != delimiter {
			return value.String(), true
		}
		if value.Len() == maxBytes {
			return "", false
		}
		value.WriteByte(delimiter)
		p.rest = p.rest[1:]
	}
}

func (p *sqlServerSelectParser) space() {
	p.rest = strings.TrimLeft(p.rest, " \t\r\n")
}

func (p *sqlServerSelectParser) keyword(keyword string) bool {
	p.space()
	end := len(keyword)
	if len(p.rest) < end || !strings.EqualFold(p.rest[:end], keyword) ||
		len(p.rest) > end && sqlServerSelectIdentifierPart(p.rest[end]) {
		return false
	}
	p.rest = p.rest[end:]
	return true
}

func (p *sqlServerSelectParser) symbol(symbol byte) bool {
	p.space()
	if len(p.rest) == 0 || p.rest[0] != symbol {
		return false
	}
	p.rest = p.rest[1:]
	return true
}

func sqlServerSelectIdentifierStart(b byte) bool {
	return b == '_' || b >= 'a' && b <= 'z' || b >= 'A' && b <= 'Z'
}

func sqlServerSelectIdentifierPart(b byte) bool {
	return sqlServerSelectIdentifierStart(b) || sqlServerSelectDigit(b)
}

func sqlServerSelectDigit(b byte) bool {
	return b >= '0' && b <= '9'
}
