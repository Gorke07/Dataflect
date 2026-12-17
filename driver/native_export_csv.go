package main

import (
	"encoding/json"
	"strings"
	"unicode"
)

func protectExportCSVCell(raw any, dbType, encoded string) (string, error) {
	var text string
	switch raw := raw.(type) {
	case string:
		text = raw
	case []byte:
		text = string(raw)
	default:
		return encoded, nil
	}
	if !csvNeedsFormulaEscape(text) {
		return encoded, nil
	}
	if jsonlExactNumber(strings.ToUpper(dbType)) {
		// Drivers return DECIMAL/NUMERIC as exact text. A negative value
		// of one of those types should stay numeric in the export.
		if _, err := json.Marshal(json.Number(text)); err == nil {
			return encoded, nil
		}
	}
	return encodeCSVCell("'"+text, dbType)
}

func csvNeedsFormulaEscape(value string) bool {
	if value == "" {
		return false
	}
	if value[0] == '\t' || value[0] == '\r' || value[0] == '\n' {
		return true
	}
	value = strings.TrimLeftFunc(value, func(char rune) bool {
		return unicode.IsSpace(char) || unicode.IsControl(char) ||
			char >= '\u200B' && char <= '\u200F' ||
			char >= '\u202A' && char <= '\u202E' ||
			char >= '\u2060' && char <= '\u2064' ||
			char >= '\u2066' && char <= '\u2069' ||
			char == '\u061C' || char == '\uFEFF' || char == '\u00AD'
	})
	for _, char := range value {
		return strings.ContainsRune("=+-@＝＋－＠", char)
	}
	return false
}
