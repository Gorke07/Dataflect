package main

import (
	"bufio"
	"bytes"
	"io"
	"regexp"
	"strconv"
	"strings"
	"unicode/utf8"
)

const (
	mysqlRestoreStatementLimit = 8 << 20
	mysqlRestoreDDLSizeLimit   = 16 << 20
	mysqlRestoreTableLimit     = 1000
	mysqlRestoreRowLimit       = 1000000
)

type mysqlRestoreTable struct {
	name        string
	fields      []string
	declaration string
	indexes     map[string]bool
	checks      int
	namedChecks []string
	foreignKeys []mysqlRestoreForeignKey
	rows        int
}

type mysqlRestoreForeignKey struct {
	name   string
	parent string
	before string
	after  string
}

type mysqlRestorePlan struct {
	tables []*mysqlRestoreTable
	byName map[string]*mysqlRestoreTable
}

func scanMySQLRestoreSQL(input io.Reader, visit func(string) error) error {
	scanner := bufio.NewScanner(input)
	scanner.Buffer(make([]byte, 64<<10), mysqlRestoreStatementLimit+1)
	scanner.Split(splitMySQLRestoreSQL)
	for scanner.Scan() {
		statement := scanner.Text()
		if strings.HasPrefix(statement, "/*") || lineComment("mysql", statement) {
			if !mysqlRestoreCommentAllowed(statement) {
				return errMySQLRestoreUnsupported
			}
			continue
		}
		if !utf8.ValidString(statement) || strings.IndexByte(statement, 0) >= 0 {
			return errMySQLRestoreUnsupported
		}
		if len(statement) < 128 && mysqlRestoreSessionLine(statement) {
			continue
		}
		if err := visit(statement); err != nil {
			return err
		}
	}
	if scanner.Err() != nil {
		return errMySQLRestoreUnsupported
	}
	return nil
}

func splitMySQLRestoreSQL(data []byte, eof bool) (int, []byte, error) {
	start := 0
	for start < len(data) && (mysqlRestoreSpace(data[start]) || data[start] == ';') {
		start++
	}
	if start == len(data) {
		return start, nil, nil
	}
	rest := data[start:]
	if bytes.HasPrefix(rest, []byte("/*")) {
		if end := bytes.Index(rest[2:], []byte("*/")); end >= 0 {
			return start + end + 4, rest[:end+4], nil
		}
	} else if rest[0] == '#' || len(rest) >= 3 && bytes.HasPrefix(rest, []byte("--")) && mysqlRestoreSpace(rest[2]) {
		if end := bytes.IndexAny(rest, "\r\n"); end >= 0 {
			return start + end + 1, rest[:end], nil
		}
		if eof {
			return len(data), rest, nil
		}
	} else {
		for i := 0; i < len(rest); i++ {
			switch rest[i] {
			case '\'', '`':
				end := mysqlRestoreQuoteEnd(rest, i)
				if end < 0 {
					if eof {
						return 0, nil, errMySQLRestoreUnsupported
					}
					return start, nil, nil
				}
				i = end - 1
			case ';':
				return start + i + 1, rest[:i], nil
			}
		}
	}
	if eof {
		return 0, nil, errMySQLRestoreUnsupported
	}
	return start, nil, nil
}

// Dump literals use single quotes with MySQL backslash escapes. Backtick
// identifiers escape a backtick by doubling it, never with backslash.
func mysqlRestoreQuoteEnd(text []byte, start int) int {
	quote := text[start]
	for i := start + 1; i < len(text); i++ {
		switch {
		case quote == '\'' && text[i] == '\\':
			i++
		case text[i] == quote:
			if i+1 < len(text) && text[i+1] == quote {
				i++
				continue
			}
			return i + 1
		}
	}
	return -1
}

// Dump prologue/epilogue directives are recognized as document metadata and
// discarded. The native connection uses fixed session settings and transaction
// boundaries regardless of the archive contents.
func mysqlRestoreSessionLine(line string) bool {
	normalized := strings.Join(strings.Fields(strings.ToUpper(line)), " ")
	switch normalized {
	case "SET @OLD_CHARACTER_SET_CLIENT=@@CHARACTER_SET_CLIENT",
		"SET @OLD_CHARACTER_SET_RESULTS=@@CHARACTER_SET_RESULTS",
		"SET @OLD_COLLATION_CONNECTION=@@COLLATION_CONNECTION",
		"SET NAMES UTF8MB4", "SET @OLD_TIME_ZONE=@@TIME_ZONE", "SET TIME_ZONE='+00:00'",
		"SET @OLD_UNIQUE_CHECKS=@@UNIQUE_CHECKS, UNIQUE_CHECKS=0",
		"SET @OLD_FOREIGN_KEY_CHECKS=@@FOREIGN_KEY_CHECKS, FOREIGN_KEY_CHECKS=0",
		"SET @OLD_SQL_MODE=@@SQL_MODE, SQL_MODE='NO_AUTO_VALUE_ON_ZERO'",
		"SET @OLD_SQL_NOTES=@@SQL_NOTES, SQL_NOTES=0",
		"SET @SAVED_CS_CLIENT = @@CHARACTER_SET_CLIENT",
		"SET CHARACTER_SET_CLIENT = UTF8MB4", "SET CHARACTER_SET_CLIENT = @SAVED_CS_CLIENT",
		"SET @OLD_AUTOCOMMIT=@@AUTOCOMMIT, @@AUTOCOMMIT=0", "COMMIT", "SET AUTOCOMMIT=@OLD_AUTOCOMMIT",
		"SET TIME_ZONE=@OLD_TIME_ZONE", "SET SQL_MODE=@OLD_SQL_MODE",
		"SET FOREIGN_KEY_CHECKS=@OLD_FOREIGN_KEY_CHECKS", "SET UNIQUE_CHECKS=@OLD_UNIQUE_CHECKS",
		"SET CHARACTER_SET_CLIENT=@OLD_CHARACTER_SET_CLIENT", "SET CHARACTER_SET_RESULTS=@OLD_CHARACTER_SET_RESULTS",
		"SET COLLATION_CONNECTION=@OLD_COLLATION_CONNECTION", "SET SQL_NOTES=@OLD_SQL_NOTES":
		return true
	default:
		return false
	}
}

func mysqlRestoreCommentAllowed(comment string) bool {
	switch {
	case strings.HasPrefix(comment, "/*!"):
		body := strings.TrimSpace(comment[3 : len(comment)-2])
		for len(body) > 0 && body[0] >= '0' && body[0] <= '9' {
			body = body[1:]
		}
		return mysqlRestoreSessionLine(body)
	case strings.HasPrefix(comment, "/*M!"):
		switch comment {
		case `/*M!999999\- enable the sandbox mode */`,
			"/*M!100616 SET @OLD_NOTE_VERBOSITY=@@NOTE_VERBOSITY, NOTE_VERBOSITY=0 */",
			"/*M!100616 SET NOTE_VERBOSITY=@OLD_NOTE_VERBOSITY */":
			return true
		default:
			return false
		}
	default:
		return !strings.HasPrefix(strings.ToUpper(comment), "/*M!")
	}
}

type mysqlRestoreSQL struct {
	text string
	pos  int
}

func mysqlRestoreSpace(c byte) bool {
	return c == ' ' || c == '\t' || c == '\n' || c == '\r' || c == '\f'
}

func (p *mysqlRestoreSQL) peek() byte {
	for p.pos < len(p.text) && mysqlRestoreSpace(p.text[p.pos]) {
		p.pos++
	}
	if p.pos == len(p.text) {
		return 0
	}
	return p.text[p.pos]
}

func (p *mysqlRestoreSQL) take(c byte) bool {
	if p.peek() != c || c == 0 {
		return false
	}
	p.pos++
	return true
}

func (p *mysqlRestoreSQL) bare() string {
	start := p.pos
	if c := p.peek(); !nativeSQLWriteLetter(c) {
		p.pos = start
		return ""
	}
	start = p.pos
	for p.pos < len(p.text) && isKeywordChar(p.text[p.pos]) {
		p.pos++
	}
	return p.text[start:p.pos]
}

func (p *mysqlRestoreSQL) word(expected string) bool {
	start := p.pos
	if strings.EqualFold(p.bare(), expected) {
		return true
	}
	p.pos = start
	return false
}

func (p *mysqlRestoreSQL) identifier() string {
	if p.peek() != '`' {
		return ""
	}
	start := p.pos
	end := quotedEnd(p.text, start, '`', false)
	if end < 0 {
		return ""
	}
	p.pos = end
	value := strings.ReplaceAll(p.text[start+1:end-1], "``", "`")
	if len(value) > 256 || strings.TrimSpace(value) == "" || strings.ContainsFunc(value, unsafeDatabasePolicyCharacter) {
		return ""
	}
	return value
}

func (p *mysqlRestoreSQL) literal() bool {
	c := p.peek()
	if c == '\'' {
		end := quotedEnd(p.text, p.pos, c, true)
		if end < 0 {
			return false
		}
		p.pos = end
		return true
	}
	if p.word("NULL") {
		return true
	}
	if strings.HasPrefix(p.text[p.pos:], "0x") || strings.HasPrefix(p.text[p.pos:], "0X") {
		p.pos += 2
		for p.pos < len(p.text) && strings.ContainsRune("0123456789abcdefABCDEF", rune(p.text[p.pos])) {
			p.pos++
		}
		// Vendor dumps can spell an empty BLOB as 0x.
		return true
	}
	start := p.pos
	for p.pos < len(p.text) && strings.ContainsRune("0123456789eE.+-", rune(p.text[p.pos])) {
		p.pos++
	}
	return p.pos > start && validMySQLRestoreNumber.MatchString(p.text[start:p.pos])
}

var validMySQLRestoreNumber = regexp.MustCompile(`^[+-]?(?:[0-9]+(?:\.[0-9]*)?|\.[0-9]+)(?:[eE][+-]?[0-9]+)?$`)

func (p *mysqlRestoreSQL) uint() bool {
	p.peek()
	start := p.pos
	for p.pos < len(p.text) && p.text[p.pos] >= '0' && p.text[p.pos] <= '9' {
		p.pos++
	}
	_, err := strconv.ParseUint(p.text[start:p.pos], 10, 64)
	return err == nil
}

func (p *mysqlRestoreSQL) column(table *mysqlRestoreTable) bool {
	switch strings.ToUpper(p.bare()) {
	case "BIT", "TINYINT", "SMALLINT", "MEDIUMINT", "INT", "INTEGER", "BIGINT", "DECIMAL", "NUMERIC",
		"FLOAT", "DOUBLE", "REAL", "DATE", "TIME", "DATETIME", "TIMESTAMP", "YEAR",
		"CHAR", "VARCHAR", "BINARY", "VARBINARY", "TINYTEXT", "TEXT", "MEDIUMTEXT", "LONGTEXT",
		"TINYBLOB", "BLOB", "MEDIUMBLOB", "LONGBLOB", "JSON":
	default:
		return false
	}
	if p.take('(') && (!p.uint() || p.take(',') && !p.uint() || !p.take(')')) {
		return false
	}
	for {
		switch {
		case p.word("UNSIGNED"), p.word("ZEROFILL"), p.word("NULL"), p.word("AUTO_INCREMENT"):
		case p.word("NOT"):
			if !p.word("NULL") {
				return false
			}
		case p.word("DEFAULT"):
			if !p.literal() && !p.timestamp() {
				return false
			}
		case p.word("ON"):
			if !p.word("UPDATE") || !p.timestamp() {
				return false
			}
		case p.word("COMMENT"):
			if p.peek() != '\'' || !p.literal() {
				return false
			}
		case p.word("CHARACTER"):
			if !p.word("SET") || p.bare() == "" {
				return false
			}
		case p.word("COLLATE"):
			if p.bare() == "" {
				return false
			}
		case p.word("CHECK"):
			if !p.check() {
				return false
			}
			table.checks++
		default:
			return true
		}
	}
}

func (p *mysqlRestoreSQL) timestamp() bool {
	if !p.word("CURRENT_TIMESTAMP") {
		return false
	}
	return !p.take('(') || p.take(')') || p.uint() && p.take(')')
}

func (p *mysqlRestoreSQL) columns(index bool) bool {
	if !p.take('(') {
		return false
	}
	for {
		if p.identifier() == "" {
			return false
		}
		if index && p.take('(') && (!p.uint() || !p.take(')')) {
			return false
		}
		if index && !p.word("ASC") {
			p.word("DESC")
		}
		if !p.take(',') {
			return p.take(')')
		}
	}
}

func (p *mysqlRestoreSQL) key(table *mysqlRestoreTable) bool {
	var name string
	var unique bool
	switch {
	case p.word("PRIMARY"):
		if !p.word("KEY") {
			return false
		}
		name, unique = "PRIMARY", true
	case p.word("UNIQUE"):
		if !p.word("KEY") {
			return false
		}
		name, unique = p.identifier(), true
	case p.word("KEY"):
		name = p.identifier()
	default:
		return false
	}
	if _, exists := table.indexes[name]; name == "" || exists || !p.columns(true) {
		return false
	}
	if p.word("USING") && !p.word("BTREE") {
		return false
	}
	if p.word("COMMENT") && (p.peek() != '\'' || !p.literal()) {
		return false
	}
	table.indexes[name] = unique
	return true
}

func (p *mysqlRestoreSQL) check() bool {
	return p.take('(') && p.checkExpression(0) && p.take(')')
}

func (p *mysqlRestoreSQL) checkExpression(depth int) bool {
	if depth >= 32 || !p.checkOperand(depth) {
		return false
	}
	compare := true
	switch {
	case p.take('='):
	case p.take('<'):
		if !p.take('=') {
			p.take('>')
		}
	case p.take('>'):
		p.take('=')
	case p.take('!'):
		if !p.take('=') {
			return false
		}
	default:
		compare = false
	}
	if compare && !p.checkOperand(depth) {
		return false
	}
	if !compare && p.word("IS") {
		p.word("NOT")
		if !p.word("NULL") {
			return false
		}
	}
	if p.word("AND") || p.word("OR") {
		return p.checkExpression(depth + 1)
	}
	return true
}

func (p *mysqlRestoreSQL) checkOperand(depth int) bool {
	if p.take('(') {
		return p.checkExpression(depth+1) && p.take(')')
	}
	if p.identifier() != "" || p.literal() {
		return true
	}
	// Fixed built-ins only, with one unqualified column argument.
	if !p.word("CHAR_LENGTH") && !p.word("LENGTH") && !p.word("OCTET_LENGTH") && !p.word("JSON_VALID") {
		return false
	}
	return p.pos < len(p.text) && p.text[p.pos] == '(' && p.take('(') && p.identifier() != "" && p.take(')')
}

func (p *mysqlRestoreSQL) foreignKey(start int, name string) (mysqlRestoreForeignKey, bool) {
	if !p.word("FOREIGN") || !p.word("KEY") || !p.columns(false) || !p.word("REFERENCES") {
		return mysqlRestoreForeignKey{}, false
	}
	p.peek()
	parentAt := p.pos
	parent := p.identifier()
	parentEnd := p.pos
	if parent == "" || !p.columns(false) {
		return mysqlRestoreForeignKey{}, false
	}
	for p.word("ON") {
		if !p.word("DELETE") && !p.word("UPDATE") {
			return mysqlRestoreForeignKey{}, false
		}
		switch {
		case p.word("CASCADE"), p.word("RESTRICT"), p.word("SET") && p.word("NULL"), p.word("NO") && p.word("ACTION"):
		default:
			return mysqlRestoreForeignKey{}, false
		}
	}
	return mysqlRestoreForeignKey{name: name, parent: parent, before: p.text[start:parentAt], after: p.text[parentEnd:p.pos]}, true
}

func parseMySQLRestoreDDL(p *mysqlRestoreSQL) (*mysqlRestoreTable, bool) {
	if !p.word("TABLE") {
		return nil, false
	}
	name := p.identifier()
	if name == "" || !p.take('(') {
		return nil, false
	}
	table := &mysqlRestoreTable{name: name, indexes: make(map[string]bool)}
	var entries []string
	for {
		p.peek()
		start := p.pos
		switch {
		case p.word("CONSTRAINT"):
			name := p.identifier()
			if name == "" {
				return nil, false
			}
			if p.word("CHECK") {
				if !p.check() {
					return nil, false
				}
				table.checks++
				table.namedChecks = append(table.namedChecks, name)
				entries = append(entries, strings.TrimSpace(p.text[start:p.pos]))
			} else {
				key, ok := p.foreignKey(start, name)
				if !ok {
					return nil, false
				}
				table.foreignKeys = append(table.foreignKeys, key)
			}
		case p.word("CHECK"):
			if !p.check() {
				return nil, false
			}
			table.checks++
			entries = append(entries, strings.TrimSpace(p.text[start:p.pos]))
		default:
			if field := p.identifier(); field != "" {
				if !p.column(table) {
					return nil, false
				}
				table.fields = append(table.fields, field)
			} else if !p.key(table) {
				return nil, false
			}
			entries = append(entries, strings.TrimSpace(p.text[start:p.pos]))
		}
		if !p.take(',') {
			break
		}
	}
	if len(table.fields) == 0 || !p.take(')') {
		return nil, false
	}
	optionsStart := p.pos
	engine := false
	for p.peek() != 0 {
		switch {
		case p.word("ENGINE"):
			if engine || !p.take('=') || !p.word("InnoDB") {
				return nil, false
			}
			engine = true
		case p.word("AUTO_INCREMENT"):
			if !p.take('=') || !p.uint() {
				return nil, false
			}
		case p.word("DEFAULT"):
			if !p.word("CHARSET") || !p.take('=') || p.bare() == "" {
				return nil, false
			}
		case p.word("COLLATE"):
			if !p.take('=') || p.bare() == "" {
				return nil, false
			}
		case p.word("COMMENT"):
			if !p.take('=') || p.peek() != '\'' || !p.literal() {
				return nil, false
			}
		default:
			return nil, false
		}
	}
	table.declaration = "(" + strings.Join(entries, ", ") + ")" + p.text[optionsStart:]
	return table, engine
}

func parseMySQLRestoreInsert(p *mysqlRestoreSQL, plan mysqlRestorePlan) (*mysqlRestoreTable, string, int, bool) {
	if !p.word("INTO") {
		return nil, "", 0, false
	}
	table := plan.byName[p.identifier()]
	if table == nil {
		return nil, "", 0, false
	}
	start := p.pos
	if p.take('(') {
		for i, field := range table.fields {
			if i > 0 && !p.take(',') || p.identifier() != field {
				return nil, "", 0, false
			}
		}
		if !p.take(')') {
			return nil, "", 0, false
		}
	}
	if !p.word("VALUES") {
		return nil, "", 0, false
	}
	for rows := 1; rows <= mysqlRestoreRowLimit; rows++ {
		if !p.take('(') {
			break
		}
		for i := range table.fields {
			if i > 0 && !p.take(',') || !p.literal() {
				return nil, "", 0, false
			}
		}
		if !p.take(')') {
			break
		}
		if !p.take(',') {
			return table, p.text[start:], rows, p.peek() == 0
		}
	}
	return nil, "", 0, false
}
