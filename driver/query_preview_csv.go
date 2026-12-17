package main

import (
	"context"
	"encoding/csv"
	"errors"
	"io"
	"os"
	"strings"
	"unicode/utf8"
)

const (
	queryPreviewCSVTextLimit    = 4 << 20
	queryPreviewCSVRequestLimit = 8 << 20
)

type queryPreviewCSV struct {
	Text string `json:"text"`
	Rows *int   `json:"rows"`
}

func exportQueryPreviewCSV(ctx context.Context, req request) (*transferResult, error) {
	ctx, cancel := context.WithTimeout(ctx, operationTimeout(req.Operation))
	defer cancel()
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	preview := req.PreviewCSV
	if preview == nil || preview.Rows == nil || *preview.Rows < 0 || *preview.Rows > maxQueryPreviewRows || len(preview.Text) > queryPreviewCSVTextLimit || !utf8.ValidString(preview.Text) {
		return nil, errors.New("Invalid query preview CSV.")
	}
	rows, err := countQueryPreviewCSVRows(preview.Text)
	if err != nil {
		return nil, err
	}
	if rows != *preview.Rows {
		return nil, errors.New("The CSV data row count does not match the query preview.")
	}
	path, err := workspaceOutputPath(req.Transfer.Path, ".csv")
	if err != nil {
		return nil, err
	}
	if err := publishExport(ctx, path, func(file *os.File) error {
		_, err := io.WriteString(file, preview.Text)
		return err
	}); err != nil {
		return nil, err
	}
	return &transferResult{Rows: rows}, nil
}

func countQueryPreviewCSVRows(text string) (int, error) {
	reader := csv.NewReader(strings.NewReader(text))
	reader.ReuseRecord = true
	// The reader fixes the record width at the header's field count. It
	// normally skips blank lines; the clipboard format quotes empty fields,
	// so a physical blank line outside a quoted field is invalid here.
	if text == "" || text[0] == '\n' || strings.HasPrefix(text, "\r\n") {
		return 0, errors.New("The query preview CSV requires a header.")
	}
	header, err := reader.Read()
	if err != nil || len(header) == 0 || len(header) > columnLimit {
		return 0, errors.New("The query preview CSV has an invalid header or too many columns.")
	}
	rows := 0
	for reader.InputOffset() < int64(len(text)) {
		rest := text[reader.InputOffset():]
		if rest[0] == '\n' || strings.HasPrefix(rest, "\r\n") {
			return 0, errors.New("The query preview CSV contains a blank record.")
		}
		if _, err := reader.Read(); err != nil {
			return 0, errors.New("The query preview CSV contains an invalid or incomplete row.")
		}
		rows++
		if rows > maxQueryPreviewRows {
			return 0, errors.New("The query preview CSV exceeds the query row limit.")
		}
	}
	return rows, nil
}
