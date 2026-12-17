package main

import (
	"context"
	"database/sql"
	"encoding/json"
	"errors"
	"io"
	"strings"
	"unicode/utf8"

	"github.com/jackc/pgx/v5/pgconn"
)

const diagnoseQuery = "diagnose-query"

type sqlDiagnosis struct {
	Kind     string `json:"kind"`
	Position *int   `json:"position,omitempty"`
}

func decodeSQLDiagnosis(input io.Reader, limit int, req *request) error {
	raw, err := io.ReadAll(io.LimitReader(input, int64(limit)+1))
	if err != nil || len(raw) > limit || !utf8.Valid(raw) || !validJSONLSurrogates(raw) {
		return errors.New("Invalid SQL diagnosis request.")
	}
	return decodeUniqueJSONObject(raw, func(key string, decoder *json.Decoder) error {
		switch key {
		case "source":
			return decodeRestoreSource(decoder, &req.Source)
		case "operation":
			return decodeRestoreValue(decoder, &req.Operation)
		case "sql":
			return decodeRestoreValue(decoder, &req.SQL)
		default:
			return errors.New("Unexpected SQL diagnosis field.")
		}
	})
}

func diagnosePostgresSQL(ctx context.Context, req request) (response, error) {
	unsupported := response{SQLDiagnosis: &sqlDiagnosis{Kind: "unsupported"}}
	if !req.nativeInvocation || req.Source.Engine != "postgres" || !req.Source.ReadOnly ||
		req.Source.Path != "" || validateReadSQLSize(req.SQL) != nil || !utf8.ValidString(req.SQL) || strings.ContainsRune(req.SQL, 0) {
		return unsupported, nil
	}
	statement, sites, err := prepareDiagnosisText(req.SQL)
	if err != nil {
		var lexical readSQLLexError
		if errors.As(err, &lexical) {
			return response{SQLDiagnosis: &sqlDiagnosis{Kind: "syntax"}}, nil
		}
		return unsupported, nil
	}
	ctx, cancel := context.WithTimeout(ctx, operationTimeout(diagnoseQuery))
	defer cancel()
	db, err := connect(req.Source, diagnoseQuery)
	if err != nil {
		return response{}, err
	}
	defer db.Close()
	tx, err := db.BeginTx(ctx, &sql.TxOptions{ReadOnly: true})
	if err != nil {
		return response{}, err
	}
	defer tx.Rollback()
	var standard string
	if err := tx.QueryRowContext(ctx, "SHOW standard_conforming_strings").Scan(&standard); err != nil {
		return response{}, err
	}
	if standard != "on" {
		return unsupported, nil
	}

	// pgx PrepareContext sends Parse and Describe. Never bind or execute the user's statement.
	stmt, err := tx.PrepareContext(ctx, statement)
	if err != nil {
		var pg *pgconn.PgError
		if !errors.As(err, &pg) {
			return response{}, err
		}
		var kind string
		switch pg.Code {
		case "42601":
			kind = "syntax"
		case "42P01":
			kind = "unknown_table"
		case "42703":
			kind = "unknown_column"
		case "42P18", "42P08":
			kind = "indeterminate_parameter"
		default:
			return response{}, err
		}
		return response{SQLDiagnosis: &sqlDiagnosis{Kind: kind, Position: originalDiagnosisPosition(statement, sites, pg.Position)}}, nil
	}
	if err := stmt.Close(); err != nil {
		return response{}, err
	}
	return response{SQLDiagnosis: &sqlDiagnosis{Kind: "valid"}}, nil
}

// Use the same marker for each occurrence as the normal text/NULL binding path,
// leaving its type unspecified so PostgreSQL can infer it from the SQL.
func prepareDiagnosisText(statement string) (string, []queryParameterSite, error) {
	var sites []queryParameterSite
	if strings.Contains(statement, "{{") {
		var err error
		sites, err = queryParameterSites("postgres", "", statement)
		if err != nil {
			return "", nil, err
		}
		statement, _, _, err = bindQueryParameterSites("postgres", statement, sites, nil)
		if err != nil {
			return "", nil, err
		}
	}
	return statement, sites, checkReadQuery("postgres", statement, "", explainQuery)
}

func originalDiagnosisPosition(rewritten string, sites []queryParameterSite, pgPosition int32) *int {
	pos := sqlDiagnosisPosition(rewritten, pgPosition)
	if pos == nil {
		return nil
	}
	removedBytes := 0
	for i, site := range sites {
		start := site.start - removedBytes
		if *pos < start {
			break
		}
		markerBytes := len(postgresParameterMarker(i))
		if *pos < start+markerBytes {
			// PostgreSQL pointed within $N. Select the start of the original placeholder.
			return &site.start
		}
		removedBytes += site.end - site.start - markerBytes
	}
	offset := *pos + removedBytes
	return &offset
}

// PostgreSQL positions count Unicode characters from one. The editor addresses UTF-8 bytes.
func sqlDiagnosisPosition(statement string, pgPosition int32) *int {
	if pgPosition <= 0 {
		return nil
	}
	position := int32(1)
	for offset := range statement {
		if position == pgPosition {
			return &offset
		}
		position++
	}
	if position == pgPosition {
		end := len(statement)
		return &end
	}
	return nil
}
