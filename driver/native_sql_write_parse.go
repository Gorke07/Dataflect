package main

import (
	"encoding/hex"
	"encoding/json"
	"errors"
	"strings"
	"unicode/utf8"
)

const nativeSQLWriteSQLBytes = 128 << 10
const nativeSQLWriteMaxFields = 50

var unsupportedNativeWrite = errors.New("unsupported reviewed SQL syntax")

type nativeSQLWriteStatement struct {
	action      string
	object      object
	assignments []nativeSQLWriteField
	predicates  []nativeSQLWriteField
}

type nativeSQLWriteField struct {
	name string
	op   string
	raw  any
}

type nativeSQLWriteToken struct {
	kind byte
	text string
}

type nativeSQLWriteParameterName string

func tokenizeNativeSQLWrite(sql, engine string) ([]nativeSQLWriteToken, error) {
	if sql == "" || len(sql) > nativeSQLWriteSQLBytes || !utf8.ValidString(sql) ||
		strings.ContainsFunc(sql, func(r rune) bool { return r < ' ' && r != '\t' && r != '\r' && r != '\n' || r == 127 }) {
		return nil, unsupportedNativeWrite
	}
	tokens := make([]nativeSQLWriteToken, 0, 32)
	identifierQuote := byte('"')
	if engine == "mysql" {
		identifierQuote = '`'
	}
	for i := 0; i < len(sql); {
		if len(tokens) == nativeSQLWriteMaxFields*8+20 {
			return nil, unsupportedNativeWrite
		}
		start, char := i, sql[i]
		switch {
		case char == ' ' || char == '\t' || char == '\n' || char == '\r':
			i++
		case char == identifierQuote || char == '\'':
			i++
			var decoded strings.Builder
			for i < len(sql) {
				if engine == "mysql" && char == '\'' && sql[i] == '\\' {
					// The two MySQL string-escape modes can disagree.
					return nil, unsupportedNativeWrite
				}
				if sql[i] != char {
					decoded.WriteByte(sql[i])
					i++
					continue
				}
				if i+1 < len(sql) && sql[i+1] == char {
					decoded.WriteByte(char)
					i += 2
					continue
				}
				break
			}
			if i == len(sql) {
				return nil, unsupportedNativeWrite
			}
			i++
			kind := byte('i')
			if char == '\'' {
				kind = 's'
			}
			tokens = append(tokens, nativeSQLWriteToken{kind, decoded.String()})
		case strings.HasPrefix(sql[i:], "{{"):
			site, err := readQueryParameterSite(sql, i)
			if err != nil {
				return nil, unsupportedNativeWrite
			}
			tokens = append(tokens, nativeSQLWriteToken{'p', site.name})
			i = site.end
		case nativeSQLWriteLetter(char):
			i++
			for i < len(sql) && (nativeSQLWriteLetter(sql[i]) || sql[i] >= '0' && sql[i] <= '9') {
				i++
			}
			kind := byte('w')
			if engine == "mysql" && i == start+1 && (char == 'X' || char == 'x') && i < len(sql) && sql[i] == '\'' {
				kind = 'x'
			}
			tokens = append(tokens, nativeSQLWriteToken{kind, sql[start:i]})
		case char >= '0' && char <= '9' || char == '-' || char == '+':
			i++
			for i < len(sql) && strings.IndexByte("0123456789eE.+-", sql[i]) >= 0 {
				i++
			}
			if i < len(sql) && (nativeSQLWriteLetter(sql[i]) || sql[i] >= utf8.RuneSelf) {
				return nil, unsupportedNativeWrite
			}
			number := strings.TrimPrefix(sql[start:i], "+")
			if _, err := json.Marshal(json.Number(number)); err != nil || number == "" {
				return nil, unsupportedNativeWrite
			}
			tokens = append(tokens, nativeSQLWriteToken{'n', number})
		case strings.IndexByte("=,().;", char) >= 0:
			i++
			tokens = append(tokens, nativeSQLWriteToken{kind: char})
		default:
			return nil, unsupportedNativeWrite
		}
	}
	return tokens, nil
}

func nativeSQLWriteLetter(char byte) bool {
	return char == '_' || char >= 'a' && char <= 'z' || char >= 'A' && char <= 'Z'
}

type nativeSQLWriteParser struct {
	engine string
	tokens []nativeSQLWriteToken
}

func parseNativeSQLWrite(sql, engine string) (nativeSQLWriteStatement, error) {
	tokens, err := tokenizeNativeSQLWrite(sql, engine)
	if err != nil {
		return nativeSQLWriteStatement{}, err
	}
	p := nativeSQLWriteParser{engine: engine, tokens: tokens}
	var action string
	switch {
	case p.word("INSERT"):
		if !p.word("INTO") {
			return nativeSQLWriteStatement{}, unsupportedNativeWrite
		}
		action = "insert"
	case p.word("UPDATE"):
		action = "update"
	case p.word("DELETE") && p.word("FROM"):
		action = "delete"
	default:
		return nativeSQLWriteStatement{}, unsupportedNativeWrite
	}
	schema, ok := p.identifier()
	if !ok || !p.take('.') {
		return nativeSQLWriteStatement{}, unsupportedNativeWrite
	}
	table, ok := p.identifier()
	if !ok {
		return nativeSQLWriteStatement{}, unsupportedNativeWrite
	}
	statement := nativeSQLWriteStatement{action: action, object: object{Schema: schema, Name: table, Kind: "table"}}
	switch action {
	case "insert":
		statement.assignments, ok = p.insertion()
	case "update":
		if !p.word("SET") {
			return nativeSQLWriteStatement{}, unsupportedNativeWrite
		}
		statement.assignments, ok = p.fields(false, ',')
	}
	if ok && action != "insert" {
		ok = p.word("WHERE")
		if ok {
			statement.predicates, ok = p.fields(true, 0)
		}
	}
	p.take(';')
	if !ok || len(p.tokens) != 0 {
		return nativeSQLWriteStatement{}, unsupportedNativeWrite
	}
	return statement, nil
}

func (p *nativeSQLWriteParser) word(upper string) bool {
	if len(p.tokens) == 0 || p.tokens[0].kind != 'w' || !strings.EqualFold(p.tokens[0].text, upper) {
		return false
	}
	p.tokens = p.tokens[1:]
	return true
}

func (p *nativeSQLWriteParser) take(kind byte) bool {
	if len(p.tokens) == 0 || p.tokens[0].kind != kind {
		return false
	}
	p.tokens = p.tokens[1:]
	return true
}

func (p *nativeSQLWriteParser) identifier() (string, bool) {
	if len(p.tokens) == 0 {
		return "", false
	}
	token := p.tokens[0]
	if !p.take('i') {
		if !p.take('w') {
			return "", false
		}
		if p.engine == "postgres" {
			token.text = strings.ToLower(token.text)
		}
		// Restrict bare identifiers to names whose SQL interpretation is
		// unambiguous in the statement grammar; the compiled SQL quotes
		// them after exact metadata validation.
		switch strings.ToUpper(token.text) {
		case "NULL", "TRUE", "FALSE", "DEFAULT", "AND", "OR", "WHERE", "VALUES", "SET",
			"ONLY", "SELECT", "INSERT", "UPDATE", "DELETE", "FROM", "INTO", "AS", "IS", "NOT",
			"RETURNING", "ON", "CONFLICT", "LIMIT", "ORDER", "GROUP", "JOIN", "WITH":
			return "", false
		}
	}
	return token.text, validBrowseColumnName(token.text)
}

func (p *nativeSQLWriteParser) literal() (any, bool) {
	if len(p.tokens) == 0 {
		return nil, false
	}
	token := p.tokens[0]
	switch {
	case p.take('s'):
		return token.text, true
	case p.take('p'):
		return nativeSQLWriteParameterName(token.text), true
	case p.take('n'):
		return json.Number(token.text), true
	case p.word("NULL"):
		return nil, true
	case p.word("TRUE"):
		return true, true
	case p.word("FALSE"):
		return false, true
	case p.take('x'):
		if len(p.tokens) == 0 {
			return nil, false
		}
		text := p.tokens[0].text
		if !p.take('s') {
			return nil, false
		}
		bytes, err := hex.DecodeString(text)
		return bytes, err == nil
	default:
		return nil, false
	}
}

func (p *nativeSQLWriteParser) insertion() ([]nativeSQLWriteField, bool) {
	if !p.take('(') {
		return nil, false
	}
	var fields []nativeSQLWriteField
	seen := make(map[string]bool)
	for {
		name, ok := p.identifier()
		if !ok || seen[name] || len(fields) == nativeSQLWriteMaxFields {
			return nil, false
		}
		seen[name] = true
		fields = append(fields, nativeSQLWriteField{name: name})
		if !p.take(',') {
			break
		}
	}
	if !p.take(')') || !p.word("VALUES") || !p.take('(') {
		return nil, false
	}
	for i := range fields {
		if i > 0 && !p.take(',') {
			return nil, false
		}
		raw, ok := p.literal()
		if !ok {
			return nil, false
		}
		fields[i].raw = raw
	}
	return fields, p.take(')')
}

func (p *nativeSQLWriteParser) fields(predicate bool, separator byte) ([]nativeSQLWriteField, bool) {
	var fields []nativeSQLWriteField
	seen := make(map[string]bool)
	for {
		name, ok := p.identifier()
		if !ok || seen[name] || len(fields) == nativeSQLWriteMaxFields {
			return nil, false
		}
		seen[name] = true
		field := nativeSQLWriteField{name: name, op: "="}
		if predicate && p.word("IS") {
			field.op = "IS NULL"
			if p.word("NOT") {
				field.op = "IS NOT NULL"
			}
			if !p.word("NULL") {
				return nil, false
			}
		} else {
			if !p.take('=') {
				return nil, false
			}
			field.raw, ok = p.literal()
			if !ok || predicate && field.raw == nil {
				return nil, false
			}
		}
		fields = append(fields, field)
		if predicate {
			if !p.word("AND") {
				return fields, true
			}
		} else if !p.take(separator) {
			return fields, true
		}
	}
}
