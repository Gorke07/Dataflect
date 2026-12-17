package main

import (
	"bytes"
	"context"
	"database/sql"
	"encoding/json"
	"errors"
	"strconv"
	"strings"
)

func (selection *nativeDataTransferSelection) UnmarshalJSON(data []byte) error {
	var wire struct {
		Key            json.RawMessage `json:"key"`
		SignedKey      json.RawMessage `json:"signed_key"`
		TypedKey       json.RawMessage `json:"typed_key"`
		SourceRevision *string         `json:"source_revision"`
		TargetRevision *string         `json:"target_revision"`
	}
	decoder := json.NewDecoder(bytes.NewReader(data))
	decoder.DisallowUnknownFields()
	if err := decoder.Decode(&wire); err != nil {
		return err
	}
	*selection = nativeDataTransferSelection{SourceRevision: wire.SourceRevision, TargetRevision: wire.TargetRevision}
	if wire.TypedKey != nil {
		if wire.Key != nil || wire.SignedKey != nil {
			return errors.New("Choose one primary key representation.")
		}
		key, err := decodeNativeDataKey(wire.TypedKey)
		selection.TypedKey = key
		return err
	}
	if wire.SignedKey == nil {
		if wire.Key != nil {
			return json.Unmarshal(wire.Key, &selection.Key)
		}
		return nil
	}
	if wire.Key != nil {
		return errors.New("Choose one primary key representation.")
	}
	key, err := decodeNativeDataSignedKey(wire.SignedKey)
	selection.SignedKey = key
	return err
}

func (selection nativeDataTransferSelection) identity() string {
	if selection.TypedKey != nil {
		return selection.TypedKey.identity()
	}
	if selection.SignedKey == nil {
		return strings.Join(selection.Key, "")
	}
	return nativeDataSignedIdentity(selection.SignedKey)
}

func nativeDataSignedIdentity(key []int64) string {
	var identity strings.Builder
	identity.Grow(len(key) * 64)
	for _, part := range key {
		identity.WriteString(nativeDataDigest("integer", strconv.AppendInt(nil, part, 10)))
	}
	return identity.String()
}

type nativeDataLookup struct {
	statement string
	args      []any
}

func nativeDataTransferLookup(ctx context.Context, tx *sql.Tx, engine string, item object, columns []nativeDataColumn, primary []int, selected []nativeDataTransferSelection, lock bool) (nativeDataLookup, error) {
	if selected[0].SignedKey == nil && selected[0].TypedKey == nil {
		query := nativeDataStatement(engine, item, columns)
		if lock && engine == "mysql" {
			query += " FOR UPDATE"
		}
		return nativeDataLookup{statement: query}, nil
	}
	keys := make([]nativeDataKey, len(selected))
	for i, selection := range selected {
		if selection.TypedKey != nil {
			keys[i] = selection.TypedKey
		} else {
			keys[i] = nativeDataKeyFromInts(selection.SignedKey)
		}
	}
	return nativeDataIndexedLookup(ctx, tx, engine, item, columns, primary, keys, lock)
}

func nativeDataIndexedLookup(ctx context.Context, tx *sql.Tx, engine string, item object, columns []nativeDataColumn, primary []int, keys []nativeDataKey, lock bool) (nativeDataLookup, error) {
	names, bounds, err := nativeDataIndexedPrimary(ctx, tx, engine, item, columns, primary)
	if err != nil {
		return nativeDataLookup{}, err
	}
	for _, key := range keys {
		if !nativeDataScanKeyFits(key, bounds) {
			return nativeDataLookup{}, &nativeDataIssue{"invalid_request"}
		}
	}
	return nativeDataKeyLookup(engine, item, columns, names, keys, lock), nil
}

func nativeDataKeyLookup(engine string, item object, columns []nativeDataColumn, names []string, selected []nativeDataKey, lock bool) nativeDataLookup {
	statement := nativeDataSelect(engine, item, columns)
	if engine == "mysql" {
		statement += nativeMySQLScanIndex
	}
	keys := make([]string, len(names))
	for i, name := range names {
		keys[i] = quote(engine, name)
	}
	binds := dataBindings{engine: engine}
	matches := make([]string, len(selected))
	for i, row := range selected {
		parts := make([]string, len(keys))
		for j, key := range keys {
			parts[j] = key + "=" + row[j].bind(&binds)
		}
		matches[i] = "(" + strings.Join(parts, " AND ") + ")"
	}
	statement += " WHERE " + strings.Join(matches, " OR ") + " LIMIT " + binds.add(int64(len(selected)+1))
	if lock {
		statement += " FOR UPDATE"
	}
	return nativeDataLookup{statement, binds.args}
}
