package main

import (
	"bytes"
	"cmp"
	"encoding/json"
	"errors"
	"slices"
	"strconv"
	"strings"
)

type nativeDataKeyPart struct {
	integer    int64
	uuid       string // Canonical lower-case hyphenated UUID, when present.
	unsigned   uint64
	isUnsigned bool
}

type nativeDataKey []nativeDataKeyPart

func (part nativeDataKeyPart) MarshalJSON() ([]byte, error) {
	if part.isUnsigned {
		return json.Marshal(struct {
			Unsigned string `json:"unsigned"`
		}{strconv.FormatUint(part.unsigned, 10)})
	}
	if part.uuid == "" {
		return strconv.AppendInt(nil, part.integer, 10), nil
	}
	return json.Marshal(struct {
		UUID string `json:"uuid"`
	}{part.uuid})
}

func (part *nativeDataKeyPart) UnmarshalJSON(raw []byte) error {
	raw = bytes.TrimSpace(raw)
	invalid := errors.New("Invalid indexed primary key component.")
	if len(raw) == 0 {
		return invalid
	}
	if raw[0] == '{' {
		var decoded nativeDataKeyPart
		var present bool
		if err := decodeUniqueJSONObject(raw, func(key string, decoder *json.Decoder) error {
			var value string
			if present || decoder.Decode(&value) != nil {
				return invalid
			}
			switch key {
			case "uuid":
				if !canonicalNativeDataUUID(value) {
					return invalid
				}
				decoded.uuid = value
			case "unsigned":
				unsigned, ok := parseNativeDataUnsigned(value)
				if !ok {
					return invalid
				}
				decoded.unsigned, decoded.isUnsigned = unsigned, true
			default:
				return invalid
			}
			present = true
			return nil
		}); err != nil || !present {
			return invalid
		}
		*part = decoded
		return nil
	}
	var value *int64
	if err := json.Unmarshal(raw, &value); err != nil || value == nil {
		return invalid
	}
	*part = nativeDataKeyPart{integer: *value}
	return nil
}

func decodeNativeDataKey(raw []byte) (nativeDataKey, error) {
	var key nativeDataKey
	if err := json.Unmarshal(raw, &key); err != nil || len(key) == 0 || len(key) > nativeDataScanMaxKey {
		return nil, errors.New("Invalid indexed primary key.")
	}
	return key, nil
}

func canonicalNativeDataUUID(value string) bool {
	if len(value) != 36 {
		return false
	}
	for i := range len(value) {
		ch := value[i]
		if i == 8 || i == 13 || i == 18 || i == 23 {
			if ch != '-' {
				return false
			}
		} else if !(ch >= '0' && ch <= '9' || ch >= 'a' && ch <= 'f') {
			return false
		}
	}
	return true
}

func parseNativeDataUnsigned(value string) (uint64, bool) {
	n, err := strconv.ParseUint(value, 10, 64)
	return n, err == nil && strconv.FormatUint(n, 10) == value
}

func nativeDataUnsignedValue(value any) (uint64, bool) {
	switch n := value.(type) {
	case uint64:
		return n, true
	case int64:
		return uint64(n), n >= 0
	default:
		text, ok := nativeDataText(n)
		if !ok {
			return 0, false
		}
		return parseNativeDataUnsigned(text)
	}
}

func nativeDataKeyFromInts(values []int64) nativeDataKey {
	if values == nil {
		return nil
	}
	key := make(nativeDataKey, len(values))
	for i, value := range values {
		key[i].integer = value
	}
	return key
}

func (key nativeDataKey) hasTypedPart() bool {
	return slices.ContainsFunc(key, func(part nativeDataKeyPart) bool { return part.uuid != "" || part.isUnsigned })
}

func (key nativeDataKey) supportsEngine(engine string) bool {
	return !slices.ContainsFunc(key, func(part nativeDataKeyPart) bool {
		return part.uuid != "" && engine != "postgres" || part.isUnsigned && engine != "mysql"
	})
}

func (key nativeDataKey) sameShape(other nativeDataKey) bool {
	return slices.EqualFunc(key, other, func(a, b nativeDataKeyPart) bool {
		return (a.uuid == "") == (b.uuid == "") && a.isUnsigned == b.isUnsigned
	})
}

func compareNativeDataKeys(left, right nativeDataKey) int {
	return slices.CompareFunc(left, right, func(a, b nativeDataKeyPart) int {
		// Canonical UUID's fixed-position hex digits preserve PostgreSQL's
		// built-in UUID byte order. Metadata validates types before comparing.
		if a.uuid != "" || b.uuid != "" {
			return strings.Compare(a.uuid, b.uuid)
		}
		if a.isUnsigned || b.isUnsigned {
			return cmp.Compare(a.unsigned, b.unsigned)
		}
		return cmp.Compare(a.integer, b.integer)
	})
}

func (key nativeDataKey) identity() string {
	var identity strings.Builder
	identity.Grow(len(key) * 64)
	for _, part := range key {
		if part.uuid != "" {
			identity.WriteString(nativeDataDigest("uuid", []byte(part.uuid)))
		} else if part.isUnsigned {
			identity.WriteString(nativeDataDigest("integer", strconv.AppendUint(nil, part.unsigned, 10)))
		} else {
			identity.WriteString(nativeDataDigest("integer", strconv.AppendInt(nil, part.integer, 10)))
		}
	}
	return identity.String()
}

func (part nativeDataKeyPart) bind(binds *dataBindings) string {
	if part.isUnsigned {
		// mysql's prepared binary protocol carries the unsigned flag.
		return binds.add(part.unsigned)
	}
	if part.uuid != "" {
		// Keep the indexed UUID column uncast. With a text parameter pgx can
		// encode the canonical string before PostgreSQL's exact UUID input.
		return binds.add(part.uuid) + "::pg_catalog.text::pg_catalog.uuid"
	}
	return binds.add(part.integer)
}

func nativeDataReadKeyPart(value any, bound nativeDataKeyBounds) (nativeDataKeyPart, bool) {
	if bound.uuid {
		uuid, ok := nativeDataText(value)
		return nativeDataKeyPart{uuid: uuid}, ok && canonicalNativeDataUUID(uuid)
	}
	if bound.unsigned {
		n, ok := nativeDataUnsignedValue(value)
		return nativeDataKeyPart{unsigned: n, isUnsigned: true}, ok
	}
	n, ok := nativeDataScanInt(value)
	return nativeDataKeyPart{integer: n}, ok && n >= bound.min && n <= bound.max
}
