package main

import (
	"errors"
	"slices"
	"strings"
)

type readSQLLexError string

func (e readSQLLexError) Error() string { return string(e) }

type readQueryPurpose uint8

const (
	workspaceQuery readQueryPurpose = iota
	boundQuery
	explainQuery
	exportQuery
	cursorQuery
)

func checkServerQuery(engine, statement string) error {
	return checkServerQueryWithMode(engine, statement, "")
}

func checkServerQueryWithMode(engine, statement, mysqlMode string) error {
	return checkReadQuery(engine, statement, mysqlMode, workspaceQuery)
}

func checkExplainQuery(engine, statement, mysqlMode string) error {
	return checkReadQuery(engine, statement, mysqlMode, explainQuery)
}

func checkReadQuery(engine, statement, mysqlMode string, purpose readQueryPurpose) error {
	single := purpose != workspaceQuery
	if single && strings.IndexByte(statement, 0) >= 0 {
		return errors.New("Remove NUL bytes from the SQL statement.")
	}
	modes := strings.Split(mysqlMode, ",")
	escapeStrings := engine == "mysql" && !slices.Contains(modes, "NO_BACKSLASH_ESCAPES")
	ansiQuotes := slices.Contains(modes, "ANSI_QUOTES")
	startMessage := "Start with a SELECT, WITH, SHOW, VALUES or EXPLAIN statement."
	singleMessage := "Query plans require a single SQL statement."
	readOnlyMessage := "Query plans are available for read-only queries."
	switch purpose {
	case boundQuery:
		startMessage = "Enter one read-only SELECT, WITH or VALUES statement for bound parameters."
		singleMessage = "Bound parameters require a single SQL statement."
		readOnlyMessage = "Bound parameters require a read-only query."
	case cursorQuery:
		startMessage = "Place the cursor in a read-only SELECT, WITH, VALUES, SHOW or TABLE statement supported by this database."
		singleMessage = "Run at cursor requires a single SQL statement."
		readOnlyMessage = "Run at cursor requires a read-only query."
	case explainQuery:
		startMessage = "Enter one SELECT or WITH query to see its estimated plan."
	case exportQuery:
		startMessage = "Enter a single read-only SELECT, WITH or VALUES query for export."
		if engine != "sqlite" {
			startMessage = "Enter a single read-only SELECT, WITH, VALUES or SHOW statement for export."
		}
		singleMessage = "Query export requires a single SQL statement."
		readOnlyMessage = "Query export requires a read-only query."
	}
	var leading, previous string
	var ended bool
	for index := 0; index < len(statement); {
		switch char := statement[index]; {
		case char == ' ' || char == '\t' || char == '\n' || char == '\r' || char == '\f':
			index++
		case lineComment(engine, statement[index:]):
			newline := strings.IndexByte(statement[index:], '\n')
			if engine == "postgres" {
				newline = strings.IndexAny(statement[index:], "\r\n")
			}
			if newline < 0 {
				index = len(statement)
			} else {
				index += newline + 1
			}
		case strings.HasPrefix(statement[index:], "/*"):
			rest := statement[index:]
			if strings.HasPrefix(rest, "/*!") || len(rest) >= 4 && strings.EqualFold(rest[:4], "/*M!") {
				return errors.New("Executable comments are unavailable in the read-only SQL workspace.")
			}
			end := blockCommentEnd(rest, engine == "postgres")
			if end < 0 {
				return readSQLLexError("Close the SQL comment before running the query.")
			}
			index += end
		case ended:
			return errors.New(singleMessage)
		case char == ';':
			if single && leading == "" {
				return errors.New(startMessage)
			}
			ended = single
			index++
		case char == '$' && engine == "postgres":
			if single && leading == "" {
				return errors.New(startMessage)
			}
			delimiter := dollarQuoteDelimiter(statement[index:])
			if delimiter == "" {
				index++
				continue
			}
			end := strings.Index(statement[index+len(delimiter):], delimiter)
			if end < 0 {
				return readSQLLexError("Close the dollar-quoted SQL string before running the query.")
			}
			index += len(delimiter)*2 + end
		case char == '\'' || char == '"' || char == '`':
			if leading == "" {
				return errors.New(startMessage)
			}
			backslashEscapes := escapeStrings && (char == '\'' || char == '"' && !ansiQuotes)
			index = quotedEnd(statement, index, char, backslashEscapes)
		case char == '[' && engine == "sqlite":
			if leading == "" {
				return errors.New(startMessage)
			}
			end := strings.IndexByte(statement[index+1:], ']')
			if end < 0 {
				return errors.New("Close the bracketed SQL identifier before running the query.")
			}
			index += end + 2
		case isKeywordChar(char):
			start := index
			for index < len(statement) && (isKeywordChar(statement[index]) || engine == "postgres" && statement[index] == '$') {
				index++
			}
			token := strings.ToUpper(statement[start:index])
			if leading == "" {
				leading = token
			}
			if token == "INTO" {
				return errors.New("SELECT INTO is unavailable in the read-only SQL workspace.")
			}
			if single {
				switch token {
				case "INSERT", "UPDATE", "DELETE", "MERGE":
					return errors.New(readOnlyMessage)
				case "SHARE":
					if previous == "FOR" {
						return errors.New(readOnlyMessage)
					}
				case "IN":
					if engine == "mysql" && previous == "LOCK" {
						return errors.New(readOnlyMessage)
					}
				}
				previous = token
			}
			if engine == "postgres" && token == "E" && index < len(statement) && statement[index] == '\'' {
				index = postgresEscapeStringEnd(statement, index)
			}
		default:
			if single && leading == "" {
				return errors.New(startMessage)
			}
			index++
		}
		if index < 0 {
			return readSQLLexError("Close the quoted SQL text before running the query.")
		}
	}
	if purpose == explainQuery && leading != "SELECT" && leading != "WITH" {
		return errors.New(startMessage)
	}
	if (purpose == exportQuery || purpose == boundQuery || purpose == cursorQuery) && leading != "SELECT" && leading != "WITH" && leading != "VALUES" &&
		!(engine != "sqlite" && leading == "SHOW") && !(engine == "postgres" && leading == "TABLE") {
		return errors.New(startMessage)
	}
	switch leading {
	case "SELECT", "WITH", "SHOW", "VALUES", "EXPLAIN", "TABLE":
		return nil
	default:
		return errors.New(startMessage)
	}
}

func blockCommentEnd(text string, nested bool) int {
	if !nested {
		end := strings.Index(text[2:], "*/")
		if end < 0 {
			return -1
		}
		return end + 4
	}
	depth := 1
	for index := 2; index+1 < len(text); index++ {
		switch text[index : index+2] {
		case "/*":
			depth++
			index++
		case "*/":
			depth--
			if depth == 0 {
				return index + 2
			}
			index++
		}
	}
	return -1
}

func dollarQuoteDelimiter(text string) string {
	if len(text) < 2 {
		return ""
	}
	if text[1] == '$' {
		return "$$"
	}
	if !isKeywordChar(text[1]) || text[1] >= '0' && text[1] <= '9' {
		return ""
	}
	for index := 2; index < len(text); index++ {
		if text[index] == '$' {
			return text[:index+1]
		}
		if !isKeywordChar(text[index]) {
			break
		}
	}
	return ""
}

func quotedEnd(text string, start int, delimiter byte, backslashEscapes bool) int {
	for index := start + 1; index < len(text); index++ {
		switch {
		case backslashEscapes && text[index] == '\\':
			index++
		case text[index] == delimiter:
			if index+1 < len(text) && text[index+1] == delimiter {
				index++
			} else {
				return index + 1
			}
		}
	}
	return -1
}

func lineComment(engine, rest string) bool {
	if engine == "mysql" && strings.HasPrefix(rest, "#") {
		return true
	}
	if !strings.HasPrefix(rest, "--") {
		return false
	}
	return engine != "mysql" || len(rest) == 2 || rest[2] <= ' '
}

func isKeywordChar(value byte) bool {
	return value >= 'A' && value <= 'Z' || value >= 'a' && value <= 'z' || value >= '0' && value <= '9' || value == '_' || value >= 0x80
}
