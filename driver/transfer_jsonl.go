package main

import (
	"bufio"
	"context"
	"database/sql"
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"math"
	"strings"
	"time"
	"unicode/utf8"
)

var errJSONLDuplicateNames = errors.New("JSON Lines export requires unique field names. Use SQL aliases to name each field.")

func streamJSONL(ctx context.Context, output io.Writer, engine string, load func(context.Context) (*sql.Rows, error)) (int, error) {
	return streamJSONLWithOptions(ctx, output, engine, exportStreamOptions{}, load)
}

func streamJSONLWithOptions(ctx context.Context, output io.Writer, engine string, options exportStreamOptions, load func(context.Context) (*sql.Rows, error)) (int, error) {
	guard := options.guard
	rowContext, cancel := context.WithCancel(ctx)
	rows, err := load(rowContext)
	if err != nil {
		cancel()
		return 0, err
	}
	// Cancel before closing on an early exit so the database need not drain
	// the remaining result after the export limit or an encoding error.
	defer rows.Close()
	defer cancel()

	names, err := rows.Columns()
	if err != nil {
		return 0, err
	}
	fieldCount := len(names)
	if guard != nil {
		names, err = guard.resultNames(names)
		if err != nil {
			return 0, err
		}
	}
	keys, err := jsonlKeys(names)
	if err != nil {
		return 0, err
	}
	types, err := rows.ColumnTypes()
	if err != nil {
		return 0, err
	}
	typeNames := make([]string, len(types))
	for i, column := range types {
		typeNames[i] = strings.ToUpper(column.DatabaseTypeName())
	}

	writer := bufio.NewWriterSize(&jsonlTransferWriter{
		ctx: rowContext, transferWriter: transferWriter{output: output, format: exportJSONL},
	}, 64*1024)
	values, pointers := make([]any, fieldCount), make([]any, fieldCount)
	for i := range values {
		pointers[i] = &values[i]
	}
	count := 0
	for rows.Next() {
		if count == transferMaxRows {
			return 0, errors.New("The result exceeds the 100,000-row JSON Lines transfer limit.")
		}
		if err := rows.Scan(pointers...); err != nil {
			return 0, err
		}
		if guard != nil {
			if err := guard.verifyRow(values); err != nil {
				return 0, err
			}
		}
		if err := writer.WriteByte('{'); err != nil {
			return 0, err
		}
		for i, key := range keys {
			if err := rowContext.Err(); err != nil {
				return 0, err
			}
			if i > 0 {
				if err := writer.WriteByte(','); err != nil {
					return 0, err
				}
			}
			if _, err := writer.Write(key); err != nil {
				return 0, err
			}
			cell, err := options.value(engine, typeNames[i], values[i])
			if err == nil {
				err = writeJSONLValue(writer, engine, typeNames[i], cell)
			}
			if err != nil {
				return 0, fmt.Errorf("row %d, field %d: %w", count+1, i+1, err)
			}
		}
		if _, err := writer.WriteString("}\n"); err != nil {
			return 0, err
		}
		count++
	}
	if err := rows.Err(); err != nil {
		return 0, err
	}
	if err := rows.Close(); err != nil {
		return 0, err
	}
	if err := rowContext.Err(); err != nil {
		return 0, err
	}
	if err := writer.Flush(); err != nil {
		return 0, err
	}
	return count, nil
}

type jsonlTransferWriter struct {
	ctx context.Context
	transferWriter
}

func (w *jsonlTransferWriter) Write(data []byte) (int, error) {
	if err := w.ctx.Err(); err != nil {
		return 0, err
	}
	return w.transferWriter.Write(data)
}

func jsonlKeys(names []string) ([][]byte, error) {
	if len(names) == 0 || len(names) > transferMaxFields {
		return nil, errors.New("JSON Lines export requires a result with 1 to 512 fields.")
	}
	seen := make(map[string]bool, len(names))
	keys := make([][]byte, len(names))
	for i, name := range names {
		if !utf8.ValidString(name) {
			return nil, errors.New("JSON Lines export requires valid UTF-8 field names.")
		}
		if seen[name] {
			return nil, errJSONLDuplicateNames
		}
		seen[name] = true
		key, err := json.Marshal(name)
		if err != nil {
			return nil, err
		}
		keys[i] = append(key, ':')
	}
	return keys, nil
}

func writeJSONLValue(writer *bufio.Writer, engine, dbType string, item any) error {
	switch value := item.(type) {
	case []byte:
		if jsonlBinaryType(engine, dbType) {
			return writeJSONLBinary(writer, value)
		}
		if len(value) > transferMaxBytes {
			return errors.New("The JSON Lines export exceeds the 128 MiB transfer limit.")
		}
		// SQL returns JSON and some exact numbers as []byte with metadata.
		return writeJSONLValue(writer, engine, dbType, string(value))
	case string:
		if engine != "sqlite" && jsonlExactNumber(dbType) {
			if value == "" {
				return errors.New("JSON Lines export requires a finite, valid JSON number.")
			}
			number, err := json.Marshal(json.Number(value))
			if err != nil {
				return errors.New("JSON Lines export requires a finite, valid JSON number.")
			}
			_, err = writer.Write(number)
			return err
		}
		return writeJSONLString(writer, value)
	case float32:
		if math.IsNaN(float64(value)) || math.IsInf(float64(value), 0) {
			return errors.New("JSON Lines cannot represent a non-finite floating-point value.")
		}
	case float64:
		if math.IsNaN(value) || math.IsInf(value, 0) {
			return errors.New("JSON Lines cannot represent a non-finite floating-point value.")
		}
	case nil, bool, int64, uint64, time.Time:
		// Supported database/sql scalar values use their standard JSON encoding.
	default:
		return errors.New("JSON Lines export encountered an unsupported database value type.")
	}
	encoded, err := json.Marshal(item)
	if err != nil {
		return err
	}
	_, err = writer.Write(encoded)
	return err
}

func jsonlExactNumber(dbType string) bool {
	switch dbType {
	case "NUMERIC", "DECIMAL", "UNSIGNED BIGINT":
		return true
	default:
		return false
	}
}

func jsonlBinaryType(engine, dbType string) bool {
	if engine == "sqlite" {
		return true // SQLite's dynamic storage class reports actual BLOBs as []byte.
	}
	switch dbType {
	case "BYTEA", "BINARY", "VARBINARY", "BLOB", "MEDIUMBLOB", "LONGBLOB", "TINYBLOB", "BIT", "GEOMETRY", "VECTOR":
		return true
	default:
		return false
	}
}

func writeJSONLBinary(writer *bufio.Writer, value []byte) error {
	if _, err := writer.WriteString(`{"$binary":"`); err != nil {
		return err
	}
	encoder := base64.NewEncoder(base64.StdEncoding, writer)
	if _, err := encoder.Write(value); err != nil {
		return err
	}
	if err := encoder.Close(); err != nil {
		return err
	}
	_, err := writer.WriteString(`"}`)
	return err
}

func writeJSONLString(writer *bufio.Writer, value string) error {
	if !utf8.ValidString(value) {
		return errors.New("JSON Lines export requires valid UTF-8 text.")
	}
	if err := writer.WriteByte('"'); err != nil {
		return err
	}
	// Escape bounded chunks to avoid allocating an escaped copy of a large
	// field, and keep each chunk's endpoints at UTF-8 rune boundaries.
	const chunkBytes = 16 * 1024
	for len(value) > 0 {
		end := min(len(value), chunkBytes)
		for end < len(value) && !utf8.RuneStart(value[end]) {
			end--
		}
		encoded, err := json.Marshal(value[:end])
		if err != nil {
			return err
		}
		if _, err := writer.Write(encoded[1 : len(encoded)-1]); err != nil {
			return err
		}
		value = value[end:]
	}
	return writer.WriteByte('"')
}
