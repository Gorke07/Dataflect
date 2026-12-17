package main

import (
	"context"
	"database/sql"
	"encoding/json"
	"errors"
	"io"
	"os"
	"os/signal"
	"slices"
	"strings"
	"syscall"
	"time"
	"unicode/utf8"
)

const (
	nativeQueryScriptOperation = "native-query-script"
	nativeQueryScriptLimit     = 8
	queryScriptProgressEnv     = "DATAFLECT_SQL_SCRIPT_PROGRESS"
	queryScriptStarted         = "DATAFLECT_SQL_SCRIPT_STARTED\n"
	// Keep enough room within the per-result wire budget for span and names.
	nativeQueryScriptGridBytes = (1 << 20) - 4096
)

type nativeQueryScriptResult struct {
	Span           querySpan `json:"sql_span"`
	Grid           *grid     `json:"grid"`
	ElapsedMS      int64     `json:"query_elapsed_ms"`
	ParameterNames []string  `json:"parameter_names,omitempty"`
}

type nativeScriptStatement struct {
	span           querySpan
	sites          []queryParameterSite
	parameterNames []string
}

type nativeQueryScriptIssue struct {
	Code      string `json:"code"`
	Statement int    `json:"statement,omitempty"`
}

func queryScriptIssue(code string, statement int) response {
	return response{QueryScriptIssue: &nativeQueryScriptIssue{Code: code, Statement: statement}}
}

func decodeNativeQueryScript(input io.Reader, byteLimit int, req *request) error {
	strict, err := strictFileExportRequest(input, byteLimit)
	if err != nil {
		return err
	}
	data, err := io.ReadAll(strict)
	if err != nil {
		return err
	}
	return decodeUniqueJSONObject(data, func(key string, decoder *json.Decoder) error {
		switch key {
		case "operation":
			return decodeRestoreValue(decoder, &req.Operation)
		case "source":
			return decodeRestoreSource(decoder, &req.Source)
		case "sql":
			return decodeRestoreValue(decoder, &req.SQL)
		case "parameters":
			var raw json.RawMessage
			if err := decoder.Decode(&raw); err != nil {
				return err
			}
			values, err := decodeNativeQueryParameters(raw)
			req.Parameters = values
			return err
		case "sql_script":
			var spans []json.RawMessage
			if err := decodeRestoreValue(decoder, &spans); err != nil {
				return err
			}
			if len(spans) == 0 || len(spans) > nativeQueryScriptLimit {
				return errors.New("Invalid SQL script spans.")
			}
			req.SQLScript = make([]querySpan, len(spans))
			for i, raw := range spans {
				span := querySpan{Start: -1, End: -1}
				if err := decodeRestoreObject(raw, map[string]any{"start": &span.Start, "end": &span.End}); err != nil {
					return err
				}
				req.SQLScript[i] = span
			}
			return nil
		case "query_row_limit":
			return decodeRestoreValue(decoder, &req.QueryRowLimit)
		case "query_timeout_seconds":
			return decodeRestoreValue(decoder, &req.QueryTimeoutSeconds)
		default:
			return errors.New("Unexpected SQL script request field.")
		}
	})
}

func executeNativeQueryScript(parent context.Context, req request) response {
	engine := req.Source.Engine
	if !req.nativeInvocation || !req.Source.ReadOnly || (engine != "postgres" && engine != "mysql") ||
		req.SQLCursor != nil || req.SQLSpan != nil ||
		!validQueryScriptSpans(req.SQL, req.SQLScript) {
		return queryScriptIssue("invalid_request", 0)
	}
	budget, err := requestedQueryTimeout(request{Operation: "query", QueryTimeoutSeconds: req.QueryTimeoutSeconds})
	if err != nil {
		return queryScriptIssue("invalid_request", 0)
	}
	if budget == 0 {
		budget = operationTimeout("query")
	}
	rowLimit := queryLimit
	if req.QueryRowLimit != nil {
		switch *req.QueryRowLimit {
		case 50, queryLimit, 500, maxQueryPreviewRows:
			rowLimit = *req.QueryRowLimit
		default:
			return queryScriptIssue("invalid_request", 0)
		}
	}

	ctx, cancel := context.WithTimeout(parent, budget)
	defer cancel()
	db, err := connectWithOptions(req.Source, nativeQueryScriptOperation, nil, budget)
	if err != nil {
		return queryScriptFailure(ctx, err, 0)
	}
	defer db.Close()
	return runNativeQueryScript(ctx, db, req, rowLimit, budget)
}

func validQueryScriptSpans(script string, spans []querySpan) bool {
	if validateReadSQLSize(script) != nil || !utf8.ValidString(script) || strings.IndexByte(script, 0) >= 0 ||
		len(spans) == 0 || len(spans) > nativeQueryScriptLimit {
		return false
	}
	previous := 0
	for _, span := range spans {
		if span.Start < previous || span.Start >= span.End || span.End > len(script) ||
			!utf8.RuneStart(script[span.Start]) || span.End < len(script) && !utf8.RuneStart(script[span.End]) {
			return false
		}
		previous = span.End
	}
	return true
}

func runNativeQueryScript(ctx context.Context, db *sql.DB, req request, rowLimit int, budget time.Duration) response {
	engine := req.Source.Engine
	tx, err := db.BeginTx(ctx, &sql.TxOptions{ReadOnly: true, Isolation: sql.LevelRepeatableRead})
	if err != nil {
		return queryScriptFailure(ctx, err, 0)
	}
	defer tx.Rollback()
	var mode, flavor string
	if engine == "mysql" {
		var version, comment string
		if err := tx.QueryRowContext(ctx, "SELECT @@session.sql_mode, VERSION(), @@version_comment").Scan(&mode, &version, &comment); err != nil {
			return queryScriptFailure(ctx, err, 0)
		}
		flavor = mysqlServerFlavor(version, comment)
		if flavor != "" {
			if err := setMySQLPreviewDeadline(ctx, tx, flavor, budget); err != nil {
				return queryScriptFailure(ctx, err, 0)
			}
		}
	} else {
		if err := tx.QueryRowContext(ctx, "SHOW standard_conforming_strings").Scan(&mode); err != nil {
			return queryScriptFailure(ctx, err, 0)
		}
		if mode != "on" {
			return queryScriptIssue("invalid_script", 0)
		}
	}

	spans, err := scanQuerySpans(engine, mode, req.SQL, -1, nativeQueryScriptLimit)
	if err != nil || !slices.Equal(spans, req.SQLScript) {
		return queryScriptIssue("invalid_script", 0)
	}
	statements, required, issue := validateNativeScriptStatements(engine, mode, req.SQL, spans)
	if issue != nil {
		return response{QueryScriptIssue: issue}
	}
	if req.Parameters == nil && len(required) != 0 {
		if err := tx.Rollback(); err != nil {
			return queryScriptFailure(ctx, err, 0)
		}
		if err := ctx.Err(); err != nil {
			return queryScriptFailure(ctx, err, 0)
		}
		return response{RequiredParameters: required}
	}
	parsed, valid := parseNativeScriptParameters(required, req.Parameters)
	if !valid {
		return queryScriptIssue("invalid_parameters", 0)
	}
	prepared := make([]*sql.Stmt, len(statements))
	arguments := make([][]any, len(statements))
	for index, statement := range statements {
		sqlText, args := rewriteQueryParameters(engine, req.SQL[statement.span.Start:statement.span.End], statement.sites, req.Parameters, parsed)
		prepared[index], err = tx.PrepareContext(ctx, sqlText)
		if err != nil {
			return queryScriptFailure(ctx, err, index+1)
		}
		// The transaction also closes its statements on rollback.
		arguments[index] = args
	}
	results := make([]nativeQueryScriptResult, 0, len(statements))
	if err := ctx.Err(); err != nil {
		return queryScriptFailure(ctx, err, 1)
	}
	if req.queryScriptProgress != nil {
		reportNativeScriptStarted(req.queryScriptProgress)
	}
	for index, statement := range prepared {
		if index > 0 {
			// Some SQL functions can change parsing settings for their own
			// session. Do not continue with the old lexical assumptions.
			modeSQL := "SHOW standard_conforming_strings"
			if engine == "mysql" {
				modeSQL = "SELECT @@session.sql_mode"
			}
			var currentMode string
			if err := tx.QueryRowContext(ctx, modeSQL).Scan(&currentMode); err != nil {
				return queryScriptFailure(ctx, err, index+1)
			}
			if currentMode != mode {
				return queryScriptIssue("invalid_script", index+1)
			}
		}
		started := time.Now()
		rows, err := statement.QueryContext(ctx, arguments[index]...)
		if err != nil {
			return queryScriptFailure(ctx, err, index+1)
		}
		grid, err := collectGridWithBudget(rows, engine, rowLimit, nativeQueryScriptGridBytes)
		if err != nil {
			return queryScriptFailure(ctx, err, index+1)
		}
		results = append(results, nativeQueryScriptResult{
			Span: statements[index].span, Grid: grid, ElapsedMS: time.Since(started).Milliseconds(), ParameterNames: statements[index].parameterNames,
		})
	}
	if err := tx.Rollback(); err != nil {
		return queryScriptFailure(ctx, err, 0)
	}
	if err := ctx.Err(); err != nil {
		return queryScriptFailure(ctx, err, 0)
	}
	return response{QueryScript: results}
}

func reportNativeScriptStarted(progress io.Writer) {
	if stream, ok := progress.(*os.File); ok && stream == os.Stderr {
		// A closed stderr pipe must not stop an otherwise valid query script.
		signals := make(chan os.Signal, 1)
		signal.Notify(signals, syscall.SIGPIPE)
		defer signal.Stop(signals)
	}
	_ = writeDriverHeader(progress, queryScriptStarted)
}

func validateNativeScriptStatements(engine, mode, script string, spans []querySpan) ([]nativeScriptStatement, []string, *nativeQueryScriptIssue) {
	statements := make([]nativeScriptStatement, 0, len(spans))
	var required []string
	occurrences := 0
	for index, span := range spans {
		original := script[span.Start:span.End]
		// Scan original text before rewriting so user-supplied native placeholders
		// cannot share a statement or script with our own generated binds.
		sites, err := scanQueryParameterSites(engine, mode, original, true)
		if err != nil {
			if errors.Is(err, errQueryParameterOccurrences) {
				return nil, nil, &nativeQueryScriptIssue{Code: "invalid_parameters"}
			}
			return nil, nil, &nativeQueryScriptIssue{Code: "unsupported_statement", Statement: index + 1}
		}
		sqlText, _ := rewriteQueryParameters(engine, original, sites, nil, nil)
		if checkReadQuery(engine, sqlText, mode, cursorQuery) != nil {
			return nil, nil, &nativeQueryScriptIssue{Code: "unsupported_statement", Statement: index + 1}
		}
		statement := nativeScriptStatement{span: span, sites: sites}
		occurrences += len(sites)
		for _, site := range sites {
			if !slices.Contains(statement.parameterNames, site.name) {
				statement.parameterNames = append(statement.parameterNames, site.name)
			}
			if !slices.Contains(required, site.name) {
				required = append(required, site.name)
			}
		}
		if occurrences > maxQueryParameterOccurrences || len(required) > maxQueryParameterNames {
			return nil, nil, &nativeQueryScriptIssue{Code: "invalid_parameters"}
		}
		statements = append(statements, statement)
	}
	return statements, required, nil
}

func parseNativeScriptParameters(required []string, values map[string]queryParameter) (map[string]any, bool) {
	if len(values) != len(required) {
		return nil, false
	}
	if len(required) == 0 {
		return nil, true
	}
	parsed := make(map[string]any, len(required))
	totalBytes := 0
	for _, name := range required {
		value, exists := values[name]
		totalBytes += len(value.Text)
		if !exists || totalBytes > maxQueryParameterTotalBytes {
			return nil, false
		}
		arg, err := parseQueryParameter(name, value)
		if err != nil {
			return nil, false
		}
		parsed[name] = arg
	}
	return parsed, true
}

func queryScriptFailure(ctx context.Context, err error, statement int) response {
	code := nativeReadIssueCode(ctx, err)
	switch code {
	case "authentication_failed", "tls_failed", "connection_failed":
		statement = 0
	}
	return queryScriptIssue(code, statement)
}
