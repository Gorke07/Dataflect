package main

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"io"
	"os"
	"strings"
	"unicode"
	"unicode/utf8"
)

const sqlFileTextLimit = 4096

func strictFileExportRequest(input io.Reader, limit int) (io.Reader, error) {
	data, err := io.ReadAll(io.LimitReader(input, int64(limit)+1))
	if err != nil {
		return nil, err
	}
	// The JSON decoder normally repairs invalid UTF-8 and unpaired escapes.
	// Reject both before decoding so an exported statement is byte-exact.
	if len(data) > limit || !utf8.Valid(data) || !json.Valid(data) || !validJSONLSurrogates(data) {
		return nil, errors.New("Invalid file export request.")
	}
	return bytes.NewReader(data), nil
}

func validSQLFileText(sql string) bool {
	return utf8.ValidString(sql) && utf8.RuneCountInString(sql) <= sqlFileTextLimit && strings.TrimSpace(sql) != "" &&
		strings.IndexFunc(sql, func(r rune) bool { return unicode.IsControl(r) && r != '\t' && r != '\r' && r != '\n' }) < 0
}

func exportSQLFile(ctx context.Context, req request) (*transferResult, error) {
	ctx, cancel := context.WithTimeout(ctx, operationTimeout("export-sql-file"))
	defer cancel()
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	sql := req.SQL
	if !validSQLFileText(sql) {
		return nil, errors.New("Enter 1–4096 characters of SQL using printable text, tabs, or line breaks.")
	}
	path, err := workspaceOutputPath(req.Transfer.Path, ".sql")
	if err != nil {
		return nil, err
	}
	if err := publishExport(ctx, path, func(file *os.File) error {
		if err := ctx.Err(); err != nil {
			return err
		}
		_, err := io.WriteString(file, sql)
		return err
	}); err != nil {
		return nil, err
	}
	return &transferResult{}, nil
}
