package main

import (
	"crypto/sha256"
	"encoding/binary"
	"encoding/hex"
	"encoding/json"
	"math"
	"strconv"
	"strings"
	"unicode/utf8"
)

func nativeDataFingerprint(kind string, raw any) (nativeDataCell, int, error) {
	return nativeDataCellFingerprint(kind, raw, true)
}

func nativeDataCellFingerprint(kind string, raw any, preview bool) (nativeDataCell, int, error) {
	if raw == nil {
		cell := nativeDataCell{Digest: nativeDataDigest("null", nil)}
		if preview {
			cell.Display.Kind = "null"
		}
		return cell, 0, nil
	}
	bad := &nativeDataIssue{"unsupported_type"}
	if kind == "binary" {
		data, ok := raw.([]byte)
		if !ok {
			return nativeDataCell{}, 0, bad
		}
		if len(data) > nativeDataMaxCellBytes {
			return nativeDataCell{}, 0, &nativeDataIssue{"limit"}
		}
		cell := nativeDataCell{Digest: nativeDataDigest(kind, data)}
		if preview {
			cell.Display = binaryPreview(data)
		}
		return cell, len(data), nil
	}

	var text, identity string
	size := 0
	switch kind {
	case "integer":
		switch integer := raw.(type) {
		case int64:
			text = strconv.FormatInt(integer, 10)
		case uint64:
			text = strconv.FormatUint(integer, 10)
		case string, []byte:
			exact, ok := nativeDataText(raw)
			if !ok {
				return nativeDataCell{}, 0, bad
			}
			if number, err := strconv.ParseInt(exact, 10, 64); err == nil {
				text = strconv.FormatInt(number, 10)
			} else if number, err := strconv.ParseUint(exact, 10, 64); err == nil {
				text = strconv.FormatUint(number, 10)
			} else {
				return nativeDataCell{}, 0, bad
			}
		default:
			return nativeDataCell{}, 0, bad
		}
		identity, size = text, len(text)
	case "decimal":
		var ok bool
		text, ok = nativeDataText(raw)
		if !ok {
			return nativeDataCell{}, 0, bad
		}
		if len(text) > nativeDataMaxCellBytes {
			return nativeDataCell{}, 0, &nativeDataIssue{"limit"}
		}
		if _, err := json.Marshal(json.Number(text)); err != nil {
			return nativeDataCell{}, 0, bad
		}
		number, err := jsonlDecimalShape(text)
		if err != nil || text == "" {
			return nativeDataCell{}, 0, bad
		}
		identity = number.digits + "e" + strconv.FormatInt(number.exponent, 10)
		if number.negative {
			identity = "-" + identity
		}
		size = len(text)
	case "float":
		var n float64
		bits := 64
		switch number := raw.(type) {
		case float32:
			n, bits = float64(number), 32
		case float64:
			n = number
		default:
			return nativeDataCell{}, 0, bad
		}
		if math.IsNaN(n) || math.IsInf(n, 0) {
			return nativeDataCell{}, 0, bad
		}
		var payload [8]byte
		binary.BigEndian.PutUint64(payload[:], math.Float64bits(n))
		cell := nativeDataCell{Digest: nativeDataDigest(kind, payload[:])}
		if preview {
			cell.Display = value{Kind: "text", Text: strconv.FormatFloat(n, 'g', -1, bits)}
		}
		return cell, len(payload), nil
	case "boolean":
		b, ok := raw.(bool)
		if !ok {
			return nativeDataCell{}, 0, bad
		}
		text = strconv.FormatBool(b)
		identity, size = text, 1
	case "text", "date", "time", "datetime", "timestamp", "uuid", "json":
		var ok bool
		text, ok = nativeDataText(raw)
		if !ok || !utf8.ValidString(text) {
			return nativeDataCell{}, 0, bad
		}
		identity, size = text, len(text)
	default:
		return nativeDataCell{}, 0, bad
	}
	if size > nativeDataMaxCellBytes {
		return nativeDataCell{}, 0, &nativeDataIssue{"limit"}
	}
	cell := nativeDataCell{Digest: nativeDataDigest(kind, []byte(identity))}
	if preview {
		cell.Display = nativeDataDisplay(text)
	}
	return cell, size, nil
}

func nativeDataText(raw any) (string, bool) {
	switch data := raw.(type) {
	case string:
		return data, true
	case []byte:
		return string(data), true
	default:
		return "", false
	}
}

func nativeDataDigest(kind string, payload []byte) string {
	digest := sha256.New()
	_, _ = digest.Write([]byte("codeyard-data-v1\x00"))
	_, _ = digest.Write([]byte(kind))
	_, _ = digest.Write([]byte{0})
	_, _ = digest.Write(payload)
	return hex.EncodeToString(digest.Sum(nil))
}

func nativeDataDisplay(text string) value {
	const displayBytes = 192
	end := min(len(text), displayBytes)
	for end < len(text) && !utf8.RuneStart(text[end]) {
		end--
	}
	prefix := text[:end]
	if nul := strings.IndexByte(prefix, 0); nul >= 0 {
		prefix = prefix[:nul]
		end = nul
	}
	if end < len(text) {
		return value{Kind: "truncated", Text: prefix + "…"}
	}
	return value{Kind: "text", Text: prefix}
}
