package main

import (
	"database/sql"
	"encoding/binary"
	"encoding/hex"
	"math"
	"strconv"
	"strings"
	"unicode/utf16"
	"unicode/utf8"
)

// This only accepts the reconstructed SELECT from buildSQLServerSelect.
// SHOWPLAN needs a SQL batch because a parameterized QueryContext uses an
// sp_executesql RPC. Replace each compiler-owned placeholder exactly once.
func sqlServerShowplanBatch(statement string, args []any) (string, error) {
	if !strings.HasPrefix(statement, "SELECT ") || !strings.HasSuffix(statement, " OPTION (EXPAND VIEWS)") ||
		len(args) > dataFilterLimit*sqlServerSelectListLimit+3 {
		return "", errSQLServerUnsupportedSelect
	}
	bindings := make(map[string]string, len(args))
	for _, arg := range args {
		named, ok := arg.(sql.NamedArg)
		if !ok || bindings[named.Name] != "" {
			return "", errSQLServerUnsupportedSelect
		}
		operand := sqlServerShowplanConstant(named)
		if operand == "" {
			return "", errSQLServerUnsupportedSelect
		}
		bindings[named.Name] = operand
	}
	var batch strings.Builder
	batch.Grow(len(statement))
	for index := 0; index < len(statement); {
		start := index
		index++
		character := statement[start]
		switch character {
		case '[':
			index = sqlServerShowplanIdentifierEnd(statement, index)
			if index == 0 {
				return "", errSQLServerUnsupportedSelect
			}
			batch.WriteString(statement[start:index])
		case '@':
			for index < len(statement) && sqlServerSelectIdentifierPart(statement[index]) {
				index++
			}
			name := statement[start+1 : index]
			operand, ok := bindings[name]
			if !ok {
				return "", errSQLServerUnsupportedSelect
			}
			delete(bindings, name)
			batch.WriteString(operand)
		default:
			if !sqlServerSelectIdentifierPart(character) && !strings.ContainsRune(" (),.<>!=*", rune(character)) {
				return "", errSQLServerUnsupportedSelect
			}
			batch.WriteByte(character)
		}
	}
	if len(bindings) != 0 {
		return "", errSQLServerUnsupportedSelect
	}
	return batch.String(), nil
}

func sqlServerShowplanIdentifierEnd(statement string, index int) int {
	for index < len(statement) {
		if statement[index] != ']' {
			index++
			continue
		}
		index++
		if index == len(statement) || statement[index] != ']' {
			return index
		}
		index++
	}
	return 0
}

func sqlServerShowplanConstant(arg sql.NamedArg) string {
	switch arg.Name {
	case "cy_top", "cy_offset", "cy_fetch":
		minimum := int64(0)
		if arg.Name == "cy_fetch" {
			minimum = 1
		}
		if count, ok := sqlServerPageCount(arg.Value, minimum); ok {
			return strconv.FormatInt(count, 10)
		}
		return ""
	}
	term, ok := strings.CutPrefix(arg.Name, "term")
	if !ok {
		return ""
	}
	filter, member, indexed := strings.Cut(term, "_")
	if !validSQLServerShowplanSlot(filter, dataFilterLimit) || indexed && !validSQLServerShowplanSlot(member, sqlServerSelectListLimit) {
		return ""
	}
	switch operand := arg.Value.(type) {
	case int64:
		return "CONVERT(bigint," + strconv.FormatInt(operand, 10) + ")"
	case string:
		return sqlServerShowplanString(operand)
	case float32:
		return sqlServerShowplanFloat("real", float64(operand))
	case float64:
		return sqlServerShowplanFloat("float", operand)
	case bool:
		if operand {
			return "CONVERT(bit,1)"
		}
		return "CONVERT(bit,0)"
	}
	return ""
}

func validSQLServerShowplanSlot(text string, limit int) bool {
	index, err := strconv.Atoi(text)
	return err == nil && index >= 0 && index < limit && strconv.Itoa(index) == text
}

func sqlServerShowplanString(value string) string {
	if len(value) > maxQueryParameterValueBytes || !utf8.ValidString(value) || strings.ContainsRune(value, 0) {
		return ""
	}
	units := utf16.Encode([]rune(value))
	bytes := make([]byte, len(units)*2)
	for index, unit := range units {
		binary.LittleEndian.PutUint16(bytes[2*index:], unit)
	}
	width := "max"
	if len(units) <= 4000 {
		width = strconv.Itoa(max(1, len(units)))
	}
	return "CONVERT(nvarchar(" + width + "),0x" + hex.EncodeToString(bytes) + ")"
}

func sqlServerShowplanFloat(kind string, value float64) string {
	if math.IsNaN(value) || math.IsInf(value, 0) {
		return ""
	}
	return "CONVERT(" + kind + "," + strconv.FormatFloat(value, 'e', -1, 64) + ")"
}
