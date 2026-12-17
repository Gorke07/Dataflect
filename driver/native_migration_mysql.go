package main

import (
	"context"
	"encoding/json"
	"strconv"
	"strings"
	"unicode/utf8"
)

func mysqlMigrationDialect(ctx context.Context, tx mysqlCatalogSession) (string, error) {
	var version, mode string
	if err := tx.QueryRowContext(ctx, "SELECT VERSION(),@@session.sql_mode").Scan(&version, &mode); err != nil {
		return "", err
	}
	for _, option := range strings.Split(mode, ",") {
		switch option {
		case "NO_FIELD_OPTIONS", "NO_KEY_OPTIONS", "NO_TABLE_OPTIONS":
			// SHOW CREATE omits declaration details in these SQL modes.
			return "", nil
		}
	}
	return version, nil
}

func mysqlAppendProof(table *catalogTable, ddl, dialect string, ansiQuotes, escape bool) (*migrationAppendProof, error) {
	clauses, suffix, ok := mysqlAppendClauses(ddl, table.Object.Name, ansiQuotes, escape)
	if !ok {
		return nil, nil
	}
	columns := make([]migrationAppendColumn, 0, len(table.Columns))
	nonColumns := make([]string, 0)
	for _, clause := range clauses {
		name, body, column := mysqlDDLIdentifier(clause, ansiQuotes)
		if column {
			i := len(columns)
			if len(nonColumns) > 0 || i >= len(table.Columns) || name != table.Columns[i].Name || body == "" {
				return nil, nil
			}
			digest, err := migrationHash(clause)
			if err != nil {
				return nil, err
			}
			metadata := table.Columns[i]
			entry := migrationAppendColumn{Name: name, Declaration: digest}
			if metadata.Nullable && metadata.PrimaryKey == 0 && (metadata.Default == nil || *metadata.Default == "NULL") {
				entry.AddType = mysqlPlainNullableAppend(body, dialect, metadata.Type)
			} else if !metadata.Nullable && metadata.PrimaryKey == 0 && metadata.Default != nil {
				entry.AddType, entry.AddDefault = mysqlAppendSignedDefault(body, dialect, metadata)
			}
			columns = append(columns, entry)
			continue
		}
		if !mysqlAppendNonColumnClause(clause) {
			return nil, nil
		}
		nonColumns = append(nonColumns, clause)
	}
	if len(columns) == 0 || len(columns) != len(table.Columns) {
		return nil, nil
	}
	facets := make(map[string]string, len(table.Facets))
	for key, hash := range table.Facets {
		if key != "object definition" {
			facets[key] = hash
		}
	}
	structure, err := mysqlMigrationStructure(dialect, suffix, nonColumns, facets)
	if err != nil {
		return nil, err
	}
	return &migrationAppendProof{Structure: structure, Columns: columns}, nil
}

func mysqlMigrationStructure(dialect, suffix string, clauses []string, facets map[string]string) (string, error) {
	return migrationHash(struct {
		Dialect string
		Options string
		Clauses []string
		Facets  map[string]string
	}{dialect, suffix, clauses, facets})
}

func mysqlAppendNonColumnClause(clause string) bool {
	for _, prefix := range []string{"PRIMARY KEY ", "UNIQUE KEY ", "KEY ", "FULLTEXT KEY ", "SPATIAL KEY ", "CONSTRAINT ", "CHECK ", "CHECK("} {
		if strings.HasPrefix(clause, prefix) {
			return true
		}
	}
	return false
}

func mysqlPlainNullableAppend(declaration, dialect, catalogType string) string {
	dataType, ok := strings.CutSuffix(declaration, " DEFAULT NULL")
	if !ok {
		return ""
	}
	// Require the explicit nullable TIMESTAMP declaration. Omitting NULL
	// can give the first timestamp a default under legacy session settings.
	if timestamp, nullable := strings.CutSuffix(dataType, " NULL"); nullable {
		if timestamp == catalogType && mysqlAppendTimeType(timestamp, "timestamp") {
			return "mysql_timestamp"
		}
		return ""
	}
	if dataType == catalogType {
		if mysqlAppendDecimalType(dataType) {
			return "mysql_decimal"
		}
		if mysqlAppendTimeType(dataType, "datetime") {
			return "mysql_datetime"
		}
	}
	if dataType == "date" {
		return "mysql_date"
	}
	return mysqlAppendIntegerType(dataType, dialect)
}

func mysqlAppendIntegerType(dataType, dialect string) string {
	if strings.Contains(strings.ToLower(dialect), "mariadb") {
		// These are the implicit display widths of signed MariaDB integers.
		switch dataType {
		case "tinyint(4)":
			dataType = "tinyint"
		case "smallint(6)":
			dataType = "smallint"
		case "mediumint(9)":
			dataType = "mediumint"
		case "int(11)":
			dataType = "int"
		case "bigint(20)":
			dataType = "bigint"
		}
	}
	switch dataType {
	case "tinyint", "smallint", "mediumint", "bigint":
		return "mysql_" + dataType
	case "int":
		return "mysql_integer"
	default:
		return ""
	}
}

func mysqlAppendSignedDefault(declaration, dialect string, metadata catalogColumn) (string, string) {
	dataType, literal, found := strings.Cut(declaration, " NOT NULL DEFAULT ")
	if !found || dataType != metadata.Type || metadata.Default == nil {
		return "", ""
	}
	addType := mysqlAppendIntegerType(dataType, dialect)
	// Oracle's SHOW CREATE quotes numeric constants. MariaDB emits bare
	// literals. Accept both exact spellings, with no escape or expression syntax.
	if len(literal) >= 2 && literal[0] == '\'' && literal[len(literal)-1] == '\'' {
		literal = literal[1 : len(literal)-1]
	}
	if !migrationSignedInteger(literal, addType) || *metadata.Default != literal {
		return "", ""
	}
	var options []*string
	if json.Unmarshal([]byte(metadata.Options), &options) != nil || len(options) != 3 ||
		options[0] == nil || *options[0] != "" || options[2] != nil {
		return "", ""
	}
	// MariaDB reports SQL NULL for a non-generated column's expression;
	// Oracle reports an empty string.
	if options[1] == nil && !strings.Contains(strings.ToLower(dialect), "mariadb") || options[1] != nil && *options[1] != "" {
		return "", ""
	}
	return addType, literal
}

func mysqlAppendDecimalType(dataType string) bool {
	contents, ok := mysqlAppendTypeArguments(dataType, "decimal(")
	if !ok {
		return false
	}
	p, s, found := strings.Cut(contents, ",")
	if !found {
		return false
	}
	precision, ok := mysqlAppendTypeNumber(p, 1, 65)
	if !ok {
		return false
	}
	_, ok = mysqlAppendTypeNumber(s, 0, min(30, precision))
	return ok
}

func mysqlAppendTimeType(dataType, name string) bool {
	if dataType == name {
		return true
	}
	contents, ok := mysqlAppendTypeArguments(dataType, name+"(")
	if !ok {
		return false
	}
	_, ok = mysqlAppendTypeNumber(contents, 1, 6)
	return ok
}

func mysqlAppendTypeArguments(dataType, prefix string) (string, bool) {
	arguments, ok := strings.CutPrefix(dataType, prefix)
	if !ok {
		return "", false
	}
	return strings.CutSuffix(arguments, ")")
}

func mysqlAppendTypeNumber(text string, lower, upper int) (int, bool) {
	number, err := strconv.Atoi(text)
	return number, err == nil && number >= lower && number <= upper && strconv.Itoa(number) == text
}

func mysqlAppendClauses(ddl, name string, ansiQuotes, escape bool) ([]string, string, bool) {
	if !utf8.ValidString(ddl) || strings.ContainsRune(ddl, 0) {
		return nil, "", false
	}
	header, ok := strings.CutPrefix(ddl, "CREATE TABLE ")
	if !ok {
		return nil, "", false
	}
	table, body, ok := mysqlDDLIdentifier(header, ansiQuotes)
	if !ok || table != name || !strings.HasPrefix(body, "(") {
		return nil, "", false
	}
	depth, start := 1, 1
	clauses := make([]string, 0)
	for i := 1; i < len(body); i++ {
		switch next := body[i]; {
		case next == '\'' || next == '"' || next == '`':
			end := quotedEnd(body, i, next, escape && (next == '\'' || next == '"' && !ansiQuotes))
			if end < 0 {
				return nil, "", false
			}
			i = end - 1
		case strings.HasPrefix(body[i:], "/*") || strings.HasPrefix(body[i:], "--") || next == '#':
			// Comment syntax in SHOW CREATE can encode executable features.
			return nil, "", false
		case next == '(':
			depth++
		case next == ',' && depth == 1:
			clauses = append(clauses, strings.TrimSpace(body[start:i]))
			start = i + 1
			if len(clauses) > catalogRecordLimit {
				return nil, "", false
			}
		case next == ')':
			depth--
			if depth != 0 {
				continue
			}
			clauses = append(clauses, strings.TrimSpace(body[start:i]))
			suffix := strings.TrimSpace(body[i+1:])
			if (suffix != "ENGINE=InnoDB" && !strings.HasPrefix(suffix, "ENGINE=InnoDB ")) ||
				strings.Contains(suffix, "PARTITION BY") || strings.Contains(suffix, "/*") {
				return nil, "", false
			}
			return clauses, suffix, true
		}
	}
	return nil, "", false
}
