package main

import (
	"errors"
	"slices"
	"strings"
	"unicode/utf8"
)

type querySpan struct {
	Start int `json:"start"`
	End   int `json:"end"`
}

var errCursorWithoutStatement = errors.New("Place the cursor inside a SQL statement, or select the statement explicitly.")

// queryAtCursor locates one statement. The caller must still validate it before execution.
func queryAtCursor(engine, mysqlMode, script string, cursor int) (querySpan, error) {
	if cursor < 0 {
		return querySpan{}, errors.New("Use a valid UTF-8 SQL script and cursor position.")
	}
	spans, err := scanQuerySpans(engine, mysqlMode, script, cursor, 1)
	if err != nil {
		return querySpan{}, err
	}
	return spans[0], nil
}

// A negative cursor collects the complete script rather than locating one statement.
func scanQuerySpans(engine, mysqlMode, script string, cursor, limit int) ([]querySpan, error) {
	if !utf8.ValidString(script) || strings.IndexByte(script, 0) >= 0 ||
		cursor < -1 || cursor > len(script) || cursor >= 0 && cursor < len(script) && !utf8.RuneStart(script[cursor]) {
		return nil, errors.New("Use a valid UTF-8 SQL script and cursor position.")
	}
	switch engine {
	case "sqlite", "postgres", "mysql":
	default:
		return nil, errors.New("Running the statement at the cursor is unavailable for this database.")
	}
	modes := strings.Split(mysqlMode, ",")
	mysqlEscapes := engine == "mysql" && !slices.Contains(modes, "NO_BACKSLASH_ESCAPES")
	ansiQuotes := slices.Contains(modes, "ANSI_QUOTES")

	start, end, depth := -1, 0, 0
	var last querySpan
	var spans []querySpan
	for index := 0; index < len(script); {
		rest := script[index:]
		char := rest[0]
		switch {
		case cursorSQLSpace(engine, char):
			index++
			continue
		case engine == "sqlite" && strings.HasPrefix(rest, "\ufeff"):
			index += len("\ufeff")
			continue
		case lineComment(engine, rest) || engine == "mysql" && strings.HasPrefix(rest, "--\x7f"):
			newline := strings.IndexByte(rest, '\n')
			if engine == "postgres" {
				newline = strings.IndexAny(rest, "\r\n")
			}
			if newline < 0 {
				index = len(script)
			} else {
				index += newline + 1
			}
			continue
		case strings.HasPrefix(rest, "/*"):
			if engine == "mysql" && (strings.HasPrefix(rest, "/*!") || len(rest) >= 4 && strings.EqualFold(rest[:4], "/*M!")) {
				return nil, errors.New("Executable MySQL comments are unavailable when running the statement at the cursor.")
			}
			length := blockCommentEnd(rest, engine == "postgres")
			if length < 0 {
				return nil, errors.New("Close the SQL comment before running the query.")
			}
			index += length
			continue
		case char == ';':
			index++
			if start < 0 {
				continue
			}
			if depth != 0 {
				return nil, errors.New("Select the statement explicitly when a semicolon appears in an open SQL expression.")
			}
			last = querySpan{Start: start, End: index}
			if cursor < 0 {
				if len(spans) == limit {
					return nil, errors.New("The SQL script contains too many statements.")
				}
				spans = append(spans, last)
			} else if start <= cursor && cursor < index {
				return []querySpan{last}, nil
			}
			start = -1
			continue
		}

		leading := start < 0
		if leading {
			if cursor >= 0 && cursor < index {
				return nil, errCursorWithoutStatement
			}
			start = index
		}

		switch {
		case char == '\\' || leading && engine == "sqlite" && char == '.':
			return nil, errors.New("SQL client commands are unavailable when running the statement at the cursor.")
		case char == '\'' || char == '"' || char == '`' && engine != "postgres":
			escapes := mysqlEscapes && (char == '\'' || char == '"' && !ansiQuotes)
			index = quotedEnd(script, index, char, escapes)
		case char == '[' && engine == "sqlite":
			close := strings.IndexByte(rest[1:], ']')
			if close < 0 {
				return nil, errors.New("Close the bracketed SQL identifier before running the query.")
			}
			index += close + 2
		case char == '$' && engine == "postgres":
			delimiter := dollarQuoteDelimiter(rest)
			if delimiter == "" {
				index++
				break
			}
			close := strings.Index(rest[len(delimiter):], delimiter)
			if close < 0 {
				return nil, errors.New("Close the dollar-quoted SQL string before running the query.")
			}
			index += len(delimiter)*2 + close
		case engine == "sqlite" && strings.ContainsRune(":@$#", rune(char)):
			length, _ := sqliteNamedBindEnd(rest)
			index += length
		case isKeywordChar(char) && (char < '0' || char > '9'):
			wordStart := index
			for index++; index < len(script) && sqlIdentifierByte(script[index]); index++ {
			}
			word := script[wordStart:index]
			if cursor >= 0 && leading && unsupportedCursorStatement(engine, word) ||
				engine == "mysql" && strings.EqualFold(word, "DELIMITER") && cursorSQLLineStart(script[:wordStart]) {
				return nil, errors.New("Procedural SQL and client scripts require selecting a SQL statement explicitly.")
			}
			if engine == "postgres" && len(word) == 1 && (char == 'E' || char == 'e') && index < len(script) && script[index] == '\'' {
				index = postgresEscapeStringEnd(script, index)
			}
		default:
			switch char {
			case '(':
				depth++
			case ')':
				depth--
			}
			index++
		}
		if index < 0 {
			return nil, errors.New("Close the quoted SQL text before running the query.")
		}
		end = index
	}
	if cursor < 0 {
		if depth != 0 || start >= 0 && len(spans) == limit {
			return nil, errors.New("The SQL script is incomplete or contains too many statements.")
		}
		if start >= 0 {
			spans = append(spans, querySpan{Start: start, End: end})
		}
		return spans, nil
	}
	if start >= 0 {
		last = querySpan{Start: start, End: end}
	}
	if last.Start <= cursor && cursor <= last.End && last.Start < last.End {
		return []querySpan{last}, nil
	}
	return nil, errCursorWithoutStatement
}

func cursorSQLSpace(engine string, char byte) bool {
	switch char {
	case ' ', '\t', '\n', '\r', '\f':
		return true
	case '\v':
		return engine != "sqlite"
	default:
		return false
	}
}

func cursorSQLLineStart(prefix string) bool {
	line := prefix[strings.LastIndexAny(prefix, "\r\n")+1:]
	return strings.Trim(line, " \t\f\v") == ""
}

func unsupportedCursorStatement(engine, word string) bool {
	switch strings.ToUpper(word) {
	case "CREATE", "BEGIN":
		return true
	case "COPY", "DO":
		return engine == "postgres"
	case "DELIMITER", "SOURCE", "SYSTEM", "CASE", "DECLARE", "FOR", "IF", "LOOP", "REPEAT", "WHILE":
		return engine == "mysql"
	default:
		return false
	}
}

// PostgreSQL carries the E string's escape rules through newline-separated literal segments.
func postgresEscapeStringEnd(script string, start int) int {
	for {
		end := quotedEnd(script, start, '\'', true)
		if end < 0 {
			return -1
		}
		newline := false
		next := end
		for next < len(script) {
			char := script[next]
			if cursorSQLSpace("postgres", char) {
				newline = newline || char == '\r' || char == '\n'
				next++
			} else if strings.HasPrefix(script[next:], "--") {
				lineEnd := strings.IndexAny(script[next:], "\r\n")
				if lineEnd < 0 {
					return end
				}
				next += lineEnd
			} else {
				break
			}
		}
		if !newline || next == len(script) || script[next] != '\'' {
			return end
		}
		start = next
	}
}
