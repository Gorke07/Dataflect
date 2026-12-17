package main

import (
	"context"
	"database/sql"
	"encoding/json"
	"errors"
	"reflect"
)

const nativeDataProbeOperation = "native-data-probe"

type nativeDataProbeRequest struct {
	LayoutRevision string          `json:"layout_revision"`
	Keys           []nativeDataKey `json:"keys"`
}

type nativeDataProbe struct {
	Revisions []*string `json:"revisions"`
}

func (input *nativeDataProbeRequest) UnmarshalJSON(data []byte) error {
	var layout string
	var rawKeys []json.RawMessage
	if err := decodeUniqueJSONObject(data, func(key string, decoder *json.Decoder) error {
		switch key {
		case "layout_revision":
			return decoder.Decode(&layout)
		case "keys":
			return decoder.Decode(&rawKeys)
		}
		return errors.New("Unknown native data probe field.")
	}); err != nil {
		return err
	}
	if !validNativeTransferDigest(layout) || len(rawKeys) == 0 || len(rawKeys) > nativeDataTransferMaxRows {
		return errors.New("Invalid native data probe keys.")
	}
	keys := make([]nativeDataKey, len(rawKeys))
	for i, raw := range rawKeys {
		var err error
		if keys[i], err = decodeNativeDataKey(raw); err != nil {
			return err
		}
	}
	*input = nativeDataProbeRequest{LayoutRevision: layout, Keys: keys}
	return nil
}

func nativeDataProbeKeys(req request) (map[string]bool, []string) {
	input := req.NativeDataProbe
	if input == nil || !req.nativeInvocation || !reflect.DeepEqual(req, request{
		nativeInvocation: true, Operation: nativeDataProbeOperation, Source: req.Source, Object: req.Object, NativeDataProbe: input,
	}) || !req.Source.ReadOnly || req.Source.Path != "" || req.Source.Engine != "postgres" && req.Source.Engine != "mysql" ||
		!validNativeTransferTable(req.Object) || !validNativeTransferDigest(input.LayoutRevision) ||
		len(input.Keys) == 0 || len(input.Keys) > nativeDataTransferMaxRows {
		return nil, nil
	}
	width := len(input.Keys[0])
	if width == 0 || width > nativeDataScanMaxKey {
		return nil, nil
	}
	keys := make(map[string]bool, len(input.Keys))
	order := make([]string, len(input.Keys))
	for i, key := range input.Keys {
		if !key.sameShape(input.Keys[0]) || !key.supportsEngine(req.Source.Engine) {
			return nil, nil
		}
		identity := key.identity()
		if keys[identity] {
			return nil, nil
		}
		keys[identity], order[i] = true, identity
	}
	return keys, order
}

func executeNativeDataProbe(ctx context.Context, req request) response {
	keys, order := nativeDataProbeKeys(req)
	if keys == nil {
		return nativeDataIssueResponse("invalid_request")
	}
	ctx, cancel := context.WithTimeout(ctx, operationTimeout(req.Operation))
	defer cancel()
	db, err := connect(req.Source, req.Operation)
	if err != nil {
		return nativeDataIssueResponse("target_unavailable")
	}
	defer db.Close()
	probe, err := readNativeDataProbe(ctx, db, req, keys, order)
	if err == nil {
		return response{NativeDataProbe: probe}
	}
	if ctx.Err() != nil {
		return nativeDataIssueResponse("cancelled")
	}
	var issue *nativeDataIssue
	if errors.As(err, &issue) {
		return response{NativeDataIssue: issue}
	}
	return nativeDataIssueResponse("failed")
}

func readNativeDataProbe(ctx context.Context, db *sql.DB, req request, keys map[string]bool, order []string) (*nativeDataProbe, error) {
	tx, err := db.BeginTx(ctx, &sql.TxOptions{ReadOnly: true, Isolation: sql.LevelRepeatableRead})
	if err != nil {
		return nil, &nativeDataIssue{"target_unavailable"}
	}
	defer tx.Rollback()
	input, engine := req.NativeDataProbe, req.Source.Engine
	columns, primary, err := nativeDataInventory(ctx, tx, engine, req.Object)
	if err != nil {
		var issue *nativeDataIssue
		if errors.As(err, &issue) && (issue.Code == "unsupported_key" || issue.Code == "unsupported_type") {
			return nil, &nativeDataIssue{"stale"}
		}
		return nil, err
	}
	layout, err := nativeDataLayout(ctx, tx, req.Source, req.Object, columns)
	if err != nil {
		return nil, nativeTransferInventoryIssue(err, "target_unavailable")
	}
	if layout != input.LayoutRevision {
		return nil, &nativeDataIssue{"stale"}
	}
	query, err := nativeDataIndexedLookup(ctx, tx, engine, req.Object, columns, primary, input.Keys, false)
	if err != nil {
		return nil, err
	}
	captured, err := captureNativeDataRows(ctx, tx, query, columns, primary, keys, false)
	if err != nil {
		return nil, err
	}
	if err := tx.Rollback(); err != nil {
		return nil, err
	}
	revisions := make([]*string, len(order))
	for i, identity := range order {
		if capture, ok := captured[identity]; ok {
			revisions[i] = &capture.row.Revision
		}
	}
	return &nativeDataProbe{Revisions: revisions}, nil
}
