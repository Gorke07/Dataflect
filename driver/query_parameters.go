package main

import (
	"encoding/json"
	"errors"
	"fmt"
	"slices"
	"strconv"
	"strings"
	"unicode/utf8"
)

const (
	maxQueryParameterNames       = 24
	maxQueryParameterNameBytes   = 64
	maxQueryParameterOccurrences = 128
	maxQueryParameterValueBytes  = 4096
	maxQueryParameterTotalBytes  = 48 * 1024
)

var errQueryParameterOccurrences = fmt.Errorf("Use SQL parameters at most %d times per query.", maxQueryParameterOccurrences)

type queryParameter struct {
	Kind string `json:"kind"`
	Text string `json:"text,omitempty"`
}

type queryParameterSite struct {
	start, end int
	name       string
}

func decodeNativeQueryParameters(data []byte) (map[string]queryParameter, error) {
	values := make(map[string]queryParameter)
	err := decodeUniqueJSONObject(data, func(name string, decoder *json.Decoder) error {
		if len(values) == maxQueryParameterNames || len(name) == 0 || len(name) > maxQueryParameterNameBytes || !queryParameterLetter(name[0]) {
			return errors.New("Invalid SQL parameter names.")
		}
		for i := 1; i < len(name); i++ {
			if char := name[i]; !queryParameterLetter(char) && (char < '0' || char > '9') {
				return errors.New("Invalid SQL parameter name.")
			}
		}
		var raw json.RawMessage
		if err := decoder.Decode(&raw); err != nil {
			return err
		}
		var value queryParameter
		if err := decodeRestoreObject(raw, map[string]any{"kind": &value.Kind, "text": &value.Text}); err != nil {
			return err
		}
		values[name] = value
		return nil
	})
	if err != nil || len(values) == 0 {
		return nil, errors.New("Invalid SQL parameters.")
	}
	return values, nil
}

// A nil values map discovers names and rewrites SQL for read-only validation.
// The caller must stop before preparing or executing the rewritten statement
// when discovery returns any required names.
func bindQueryParameters(engine, mysqlMode, statement string, values map[string]queryParameter) (string, []any, []string, error) {
	var sites []queryParameterSite
	if strings.Contains(statement, "{{") {
		var err error
		sites, err = queryParameterSites(engine, mysqlMode, statement)
		if err != nil {
			return "", nil, nil, err
		}
	}
	return bindQueryParameterSites(engine, statement, sites, values)
}

func bindQueryParameterSites(engine, statement string, sites []queryParameterSite, values map[string]queryParameter) (string, []any, []string, error) {
	if len(sites) == 0 {
		if len(values) > 0 {
			return "", nil, nil, errors.New("This query has no SQL parameters.")
		}
		return statement, nil, nil, nil
	}

	var required []string
	parsed := make(map[string]any)
	totalBytes := 0
	for _, site := range sites {
		if _, seen := parsed[site.name]; seen {
			continue
		}
		if len(required) == maxQueryParameterNames {
			return "", nil, nil, fmt.Errorf("Use at most %d distinct SQL parameter names.", maxQueryParameterNames)
		}
		required = append(required, site.name)
		parsed[site.name] = nil
		if values == nil {
			continue
		}
		value, exists := values[site.name]
		if !exists {
			return "", nil, nil, fmt.Errorf("Provide a value for SQL parameter %s.", site.name)
		}
		totalBytes += len(value.Text)
		if totalBytes > maxQueryParameterTotalBytes {
			return "", nil, nil, fmt.Errorf("SQL parameter values exceed %d bytes in total.", maxQueryParameterTotalBytes)
		}
		arg, err := parseQueryParameter(site.name, value)
		if err != nil {
			return "", nil, nil, err
		}
		parsed[site.name] = arg
	}
	if values != nil && len(values) != len(required) {
		return "", nil, nil, errors.New("Remove values for SQL parameters absent from this query.")
	}
	sql, args := rewriteQueryParameters(engine, statement, sites, values, parsed)
	return sql, args, required, nil
}

func rewriteQueryParameters(engine, statement string, sites []queryParameterSite, values map[string]queryParameter, parsed map[string]any) (string, []any) {
	if len(sites) == 0 {
		return statement, nil
	}
	var sql strings.Builder
	sql.Grow(len(statement))
	var args []any
	if values != nil {
		args = make([]any, 0, len(sites))
	}
	previous := 0
	for index, site := range sites {
		sql.WriteString(statement[previous:site.start])
		if engine == "postgres" {
			var cast string
			switch values[site.name].Kind {
			case "integer":
				cast = "::bigint"
			case "real":
				cast = "::double precision"
			case "boolean":
				cast = "::boolean"
			}
			// The fixed casts preserve native scalar types in otherwise untyped
			// projections. Text and NULL retain the server's contextual inference.
			if cast != "" {
				sql.WriteByte('(')
			}
			sql.WriteString(postgresParameterMarker(index))
			if cast != "" {
				sql.WriteString(cast)
				sql.WriteByte(')')
			}
		} else {
			sql.WriteByte('?')
		}
		if values != nil {
			args = append(args, parsed[site.name])
		}
		previous = site.end
	}
	sql.WriteString(statement[previous:])
	return sql.String(), args
}

func postgresParameterMarker(index int) string {
	return "$" + strconv.Itoa(index+1)
}

func queryParameterSites(engine, mysqlMode, statement string) ([]queryParameterSite, error) {
	return scanQueryParameterSites(engine, mysqlMode, statement, false)
}

func scanQueryParameterSites(engine, mysqlMode, statement string, rejectNativeBind bool) ([]queryParameterSite, error) {
	modes := strings.Split(mysqlMode, ",")
	mysqlEscapes := engine == "mysql" && !slices.Contains(modes, "NO_BACKSLASH_ESCAPES")
	ansiQuotes := slices.Contains(modes, "ANSI_QUOTES")
	var sites []queryParameterSite
	var nativeBind bool
	for index := 0; index < len(statement); {
		rest := statement[index:]
		char := rest[0]
		switch {
		case lineComment(engine, rest):
			newline := strings.IndexByte(rest, '\n')
			if engine == "postgres" {
				newline = strings.IndexAny(rest, "\r\n")
			}
			if newline < 0 {
				index = len(statement)
			} else {
				index += newline + 1
			}
		case strings.HasPrefix(rest, "/*"):
			end := blockCommentEnd(rest, engine == "postgres")
			if end < 0 {
				return nil, readSQLLexError("Close the SQL comment before running the query.")
			}
			index += end
		case char == '\'' || char == '"' || char == '`' && engine != "postgres":
			escapes := mysqlEscapes && (char == '\'' || char == '"' && !ansiQuotes)
			index = quotedEnd(statement, index, char, escapes)
		case char == '[' && engine == "sqlite":
			end := strings.IndexByte(rest[1:], ']')
			if end < 0 {
				return nil, errors.New("Close the bracketed SQL identifier before running the query.")
			}
			index += end + 2
		case char == '$' && engine == "postgres":
			delimiter := dollarQuoteDelimiter(rest)
			if delimiter == "" {
				nativeBind = nativeBind || len(rest) > 1 && rest[1] >= '0' && rest[1] <= '9'
				index++
				continue
			}
			end := strings.Index(rest[len(delimiter):], delimiter)
			if end < 0 {
				return nil, readSQLLexError("Close the dollar-quoted SQL string before running the query.")
			}
			index += len(delimiter)*2 + end
		case strings.HasPrefix(rest, "{{"):
			if len(sites) == maxQueryParameterOccurrences {
				return nil, errQueryParameterOccurrences
			}
			site, err := readQueryParameterSite(statement, index)
			if err != nil {
				return nil, err
			}
			sites = append(sites, site)
			index = site.end
		case char == '?' && engine != "postgres":
			nativeBind = true
			index++
		case engine == "sqlite" && strings.ContainsRune(":@$#", rune(char)):
			end, named := sqliteNamedBindEnd(rest)
			nativeBind = nativeBind || named
			index += end
		case isKeywordChar(char) && (char < '0' || char > '9'):
			start := index
			for index++; index < len(statement) && sqlIdentifierByte(statement[index]); index++ {
			}
			if engine == "postgres" && index == start+1 && (char == 'e' || char == 'E') &&
				index < len(statement) && statement[index] == '\'' {
				index = postgresEscapeStringEnd(statement, index)
			}
		default:
			index++
		}
		if index < 0 {
			return nil, readSQLLexError("Close the quoted SQL text before running the query.")
		}
	}
	if nativeBind && (rejectNativeBind || len(sites) > 0) {
		return nil, errors.New("Use only {{name}} placeholders to bind values in a parameterized query.")
	}
	return sites, nil
}

func sqlIdentifierByte(char byte) bool {
	return isKeywordChar(char) || char == '$'
}

func sqliteNamedBindEnd(rest string) (int, bool) {
	end := 1
	named := false
	for end < len(rest) {
		if sqlIdentifierByte(rest[end]) {
			named = true
			end++
		} else if strings.HasPrefix(rest[end:], "::") {
			end += 2
		} else {
			break
		}
	}
	// SQLite named variables can include a Tcl-style parenthesized suffix.
	if named && end < len(rest) && rest[end] == '(' {
		suffixEnd := strings.IndexAny(rest[end+1:], ") \t\r\n\v\f")
		if suffixEnd >= 0 && rest[end+1+suffixEnd] == ')' {
			end += suffixEnd + 2
		}
	}
	return end, named
}

func queryParameterLetter(char byte) bool {
	return char >= 'a' && char <= 'z' || char >= 'A' && char <= 'Z' || char == '_'
}

func readQueryParameterSite(statement string, start int) (queryParameterSite, error) {
	nameStart := start + 2
	end := nameStart
	for ; end < len(statement) && end-nameStart < maxQueryParameterNameBytes; end++ {
		char := statement[end]
		if !queryParameterLetter(char) && (end == nameStart || char < '0' || char > '9') {
			break
		}
	}
	if end == nameStart || !strings.HasPrefix(statement[end:], "}}") {
		return queryParameterSite{}, fmt.Errorf("Use {{name}} with an ASCII letter or underscore first and at most %d letters, digits, or underscores.", maxQueryParameterNameBytes)
	}
	if start > 0 && sqlIdentifierByte(statement[start-1]) || end+2 < len(statement) && sqlIdentifierByte(statement[end+2]) {
		return queryParameterSite{}, errors.New("Separate SQL parameters from adjacent words or numbers.")
	}
	return queryParameterSite{start: start, end: end + 2, name: statement[nameStart:end]}, nil
}

func parseQueryParameter(name string, value queryParameter) (any, error) {
	if len(value.Text) > maxQueryParameterValueBytes {
		return nil, fmt.Errorf("SQL parameter %s exceeds %d bytes.", name, maxQueryParameterValueBytes)
	}
	if strings.IndexByte(value.Text, 0) >= 0 || !utf8.ValidString(value.Text) {
		return nil, fmt.Errorf("SQL parameter %s must use valid UTF-8 with no NUL bytes.", name)
	}
	switch value.Kind {
	case "text":
		return value.Text, nil
	case "null":
		if value.Text == "" {
			return nil, nil
		}
		return nil, fmt.Errorf("SQL parameter %s must leave its value empty for NULL.", name)
	case "integer":
		if number, err := strconv.ParseInt(value.Text, 10, 64); err == nil {
			return number, nil
		}
		return nil, fmt.Errorf("SQL parameter %s must use a signed 64-bit decimal integer.", name)
	case "real":
		if number, err := finiteNumber(value.Text); err == nil {
			return number, nil
		}
		return nil, fmt.Errorf("SQL parameter %s must use a finite decimal number.", name)
	case "boolean":
		switch value.Text {
		case "true":
			return true, nil
		case "false":
			return false, nil
		default:
			return nil, fmt.Errorf("SQL parameter %s must use true or false.", name)
		}
	default:
		return nil, fmt.Errorf("Choose a supported value type for SQL parameter %s.", name)
	}
}
