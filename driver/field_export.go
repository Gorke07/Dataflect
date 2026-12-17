package main

import (
	"context"
	"database/sql"
	"errors"
	"os"
	"slices"
	"strconv"
	"strings"
	"unicode/utf8"
)

const fieldExportLimit = 32 * 1024 * 1024

type fieldExport struct {
	Bytes int64 `json:"bytes"`
}

func exportField(ctx context.Context, db *sql.DB, req request) (*fieldExport, error) {
	ext := ".txt"
	switch req.FieldKind {
	case "text":
	case "blob":
		ext = ".bin"
	default:
		return nil, errors.New("Choose a text or binary field to export.")
	}
	path, err := workspaceOutputPath(req.Transfer.Path, ext)
	if err != nil {
		return nil, err
	}
	if req.Object.Kind != "table" || req.Field == "" || len(req.Field) > inspectHeaderLimit {
		return nil, errors.New("Choose a field from an inspected table row.")
	}
	result := &fieldExport{}
	if err := publishExport(ctx, path, func(file *os.File) error {
		count, err := writeInspectedField(ctx, db, req, file)
		result.Bytes = int64(count)
		return err
	}); err != nil {
		return nil, err
	}
	return result, nil
}

func writeInspectedField(ctx context.Context, db *sql.DB, req request, file *os.File) (int, error) {
	tx, err := db.BeginTx(ctx, &sql.TxOptions{ReadOnly: true})
	if err != nil {
		return 0, err
	}
	defer tx.Rollback()
	lookup, err := prepareInspectionLookup(ctx, tx, req)
	if err != nil {
		return 0, err
	}
	index := slices.IndexFunc(lookup.fields, func(col column) bool { return col.Name == req.Field })
	if index < 0 {
		return 0, errors.New("The selected field no longer exists. Reload the row.")
	}
	field := lookup.fields[index]
	parts := inspectionColumnSQL(lookup.engine, field, lookup.postgresBinary[field.Name])
	rawLimit := fieldExportLimit
	if lookup.encoding != nil && req.FieldKind == "text" {
		// UTF-16 ASCII may need twice as many source bytes as UTF-8 output.
		rawLimit *= 2
	}
	match := "(" + parts.kind + ")='" + req.FieldKind + "' AND " + parts.length + "<=" + strconv.Itoa(rawLimit)
	lossless := "TRUE"
	if lookup.engine == "mysql" && req.FieldKind == "text" {
		lossless, err = mysqlFieldLosslessSQL(ctx, tx, req.Object, field.Name)
		if err != nil {
			return 0, err
		}
	}
	verified := "CASE WHEN " + match + " THEN (" + lossless + ") ELSE FALSE END"
	body := "CASE WHEN " + match + " AND (" + lossless + ") THEN " + parts.bytes + " ELSE NULL END"
	var actualKind string
	var byteCount sql.NullInt64
	var valid bool
	var content []byte
	if err := lookup.read(ctx, tx, []string{parts.kind, parts.length, verified, body}, []any{&actualKind, &byteCount, &valid, &content}); err != nil {
		return 0, err
	}
	if actualKind != req.FieldKind || !byteCount.Valid {
		return 0, errors.New("The selected field changed kind or is NULL. Reload the row.")
	}
	if byteCount.Int64 > int64(rawLimit) {
		return 0, fieldExportTooLarge()
	}
	if !valid {
		return 0, fieldExportInvalidText()
	}
	if byteCount.Int64 < 0 || int64(len(content)) != byteCount.Int64 {
		return 0, errors.New("The database did not return the complete field.")
	}
	if err := tx.Rollback(); err != nil {
		return 0, err
	}
	if err := ctx.Err(); err != nil {
		return 0, err
	}
	if actualKind == "text" {
		if lookup.encoding != nil {
			text, invalid, overflow := decodeInspectionUTF16(content, false, lookup.encoding, fieldExportLimit)
			if overflow {
				return 0, fieldExportTooLarge()
			}
			if invalid {
				return 0, fieldExportInvalidText()
			}
			return file.WriteString(text)
		}
		if !utf8.Valid(content) {
			return 0, fieldExportInvalidText()
		}
	}
	return file.Write(content)
}

func mysqlFieldLosslessSQL(ctx context.Context, tx *sql.Tx, table object, name string) (string, error) {
	var charset sql.NullString
	err := tx.QueryRowContext(ctx, `SELECT CHARACTER_SET_NAME FROM INFORMATION_SCHEMA.COLUMNS
		WHERE TABLE_SCHEMA=? AND TABLE_NAME=? AND COLUMN_NAME=?`, table.Schema, table.Name, name).Scan(&charset)
	if err != nil {
		return "", err
	}
	if !charset.Valid {
		return "TRUE", nil
	}
	if charset.String == "" || strings.IndexFunc(charset.String, func(c rune) bool {
		return !(c >= 'a' && c <= 'z' || c >= 'A' && c <= 'Z' || c >= '0' && c <= '9' || c == '_')
	}) >= 0 {
		return "", fieldExportInvalidText()
	}
	field := quote("mysql", name)
	normalized := "CAST(" + field + " AS CHAR CHARACTER SET utf8mb4)"
	return "CAST(CONVERT(" + normalized + " USING " + charset.String + ") AS BINARY)=CAST(" + field + " AS BINARY)", nil
}

func fieldExportTooLarge() error {
	return errors.New("Field export supports files up to 32 MiB.")
}

func fieldExportInvalidText() error {
	return errors.New("This field cannot be exported losslessly as UTF-8 text.")
}
