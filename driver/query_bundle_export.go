package main

import (
	"context"
	"encoding/json"
	"errors"
	"os"
	"strings"
	"unicode"
	"unicode/utf8"
)

const (
	queryBundleRequestLimit = 2 * 1024 * 1024
	queryBundleEntryLimit   = 64
	queryBundleNameLimit    = 80
	queryBundleSuffix       = ".dataflect-queries.json"
)

type queryBundle struct {
	Version int                `json:"version"`
	Queries []queryBundleEntry `json:"queries"`
}

type queryBundleEntry struct {
	Name string `json:"name"`
	SQL  string `json:"sql"`
}

func exportQueryBundle(ctx context.Context, req request) (*transferResult, error) {
	ctx, cancel := context.WithTimeout(ctx, operationTimeout(req.Operation))
	defer cancel()
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	bundle := req.QueryBundle
	if bundle == nil || bundle.Version != 1 || len(bundle.Queries) == 0 || len(bundle.Queries) > queryBundleEntryLimit {
		return nil, errors.New("A version 1 query bundle must contain 1–64 queries.")
	}
	for _, entry := range bundle.Queries {
		if !utf8.ValidString(entry.Name) || utf8.RuneCountInString(entry.Name) > queryBundleNameLimit ||
			strings.TrimSpace(entry.Name) == "" || strings.IndexFunc(entry.Name, unicode.IsControl) >= 0 {
			return nil, errors.New("Enter 1–80 printable characters for each query name.")
		}
		if !validSQLFileText(entry.SQL) {
			return nil, errors.New("Each query must contain 1–4096 characters of SQL using printable text, tabs, or line breaks.")
		}
	}
	path, err := workspaceOutputPath(req.Transfer.Path, queryBundleSuffix)
	if err != nil {
		return nil, err
	}
	if err := publishExport(ctx, path, func(file *os.File) error {
		encoder := json.NewEncoder(file)
		encoder.SetEscapeHTML(false)
		return encoder.Encode(bundle)
	}); err != nil {
		return nil, err
	}
	return &transferResult{}, nil
}
