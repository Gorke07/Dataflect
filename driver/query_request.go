package main

import (
	"context"
	"database/sql"
	"errors"
	"fmt"
	"strings"
	"time"
	"unicode/utf8"

	"github.com/go-sql-driver/mysql"
	"github.com/jackc/pgx/v5/pgconn"
)

const (
	maxQueryPreviewRows = 1000
	// Keep the encoded grid well below the view and CSV limits. Reserve space
	// for the response envelope, cursor span, and elapsed time.
	queryPreviewGridBytes = (3 << 20) - 1024
)

func runQueryRequest(ctx context.Context, db *sql.DB, req request) (response, error) {
	if err := validateReadSQLSize(req.SQL); err != nil {
		return response{}, err
	}
	purpose := workspaceQuery
	format := formatForExport(req.Operation)
	var path string
	if req.Operation == "explain" {
		purpose = explainQuery
	} else if req.Operation == "export-query-csv" || req.Operation == "export-query-jsonl" {
		purpose = exportQuery
		var err error
		path, err = format.outputPath(req.Transfer.Path)
		if err != nil {
			return response{}, err
		}
	}
	engine := req.Source.Engine
	var prepareOn preparer = db
	var rollback func() error
	var mysqlMode string
	var timeoutTxn *sql.Tx
	var mysqlFlavor string
	if engine != "sqlite" {
		tx, err := db.BeginTx(ctx, &sql.TxOptions{ReadOnly: true})
		if err != nil {
			return response{}, err
		}
		defer tx.Rollback()
		prepareOn, rollback = tx, tx.Rollback
		if engine == "mysql" {
			if req.nativeInvocation && req.Source.ReadOnly && purpose != exportQuery {
				var version, comment string
				if err := tx.QueryRowContext(ctx, "SELECT @@session.sql_mode, VERSION(), @@version_comment").Scan(&mysqlMode, &version, &comment); err != nil {
					return response{}, err
				}
				mysqlFlavor = mysqlServerFlavor(version, comment)
				timeoutTxn = tx
			} else if err := tx.QueryRowContext(ctx, "SELECT @@session.sql_mode").Scan(&mysqlMode); err != nil {
				return response{}, err
			}
		} else if engine == "postgres" && req.SQLCursor != nil {
			var standardStrings string
			if err := tx.QueryRowContext(ctx, "SHOW standard_conforming_strings").Scan(&standardStrings); err != nil {
				return response{}, err
			}
			if standardStrings != "on" {
				return response{}, errors.New("Running at the cursor requires PostgreSQL standard_conforming_strings to be on.")
			}
		}
	}
	statement := req.SQL
	var span *querySpan
	if req.SQLCursor != nil {
		resolved, err := queryAtCursor(engine, mysqlMode, statement, *req.SQLCursor)
		if err != nil {
			return response{}, err
		}
		if resolved.Start < 0 || resolved.End > len(statement) || resolved.Start >= resolved.End || !utf8.ValidString(statement[resolved.Start:resolved.End]) {
			return response{}, errors.New("The SQL statement at the cursor could not be determined reliably.")
		}
		if req.SQLSpan != nil && *req.SQLSpan != resolved {
			return response{}, errors.New("The SQL statement at the cursor changed. Run it again to review its parameters.")
		}
		span = &resolved
		statement = statement[resolved.Start:resolved.End]
		purpose = cursorQuery
	}
	var args []any
	var required []string
	if req.Parameters != nil || strings.Contains(statement, "{{") {
		var err error
		statement, args, required, err = bindQueryParameters(engine, mysqlMode, statement, req.Parameters)
		if err != nil {
			return response{}, err
		}
		if purpose == workspaceQuery && (len(args) > 0 || len(required) > 0) {
			purpose = boundQuery
		}
	}
	directSQLite := engine == "sqlite" && purpose == workspaceQuery
	if !directSQLite {
		if err := checkReadQuery(engine, statement, mysqlMode, purpose); err != nil {
			return response{}, err
		}
	}
	if req.Parameters == nil && len(required) != 0 {
		return response{RequiredParameters: required, SQLSpan: span}, nil
	}
	if purpose == explainQuery {
		if engine == "sqlite" {
			statement = "EXPLAIN QUERY PLAN " + statement
		} else {
			statement = "EXPLAIN " + statement
		}
	}
	maxRows, gridBudget := queryLimit, 0
	if req.Operation == "query" {
		gridBudget = queryPreviewGridBytes
		if req.QueryRowLimit != nil {
			maxRows = *req.QueryRowLimit
		}
	}
	resultError := func(err error) error {
		if mysqlFlavor != "" && mysqlStatementTimedOut(mysqlFlavor, err) {
			return errQueryPreviewTimeLimit
		}
		// Let the budget wrapper recognize a real PostgreSQL timeout before
		// the bound-query path replaces server diagnostics with SQLSTATE.
		if nativeReadRequest(req) || req.QueryTimeoutSeconds != nil && postgresStatementTimedOut(err) {
			return err
		}
		return queryResultError(err, len(args) != 0)
	}
	if engine == "sqlite" && purpose != exportQuery {
		// sql.Open is lazy. Lease a connection before timing the query so the
		// file open and read-only connection hook are excluded from the result.
		conn, err := db.Conn(ctx)
		if err != nil {
			return response{}, resultError(err)
		}
		defer conn.Close()
		if directSQLite {
			started := time.Now()
			rows, err := conn.QueryContext(ctx, statement)
			if err != nil {
				return response{}, err
			}
			result, err := collectGridWithBudget(rows, engine, maxRows, gridBudget)
			if err != nil {
				return response{}, err
			}
			return timedQueryGrid(result, nil, started), nil
		}
		prepareOn = conn
	}
	var started time.Time
	if mysqlFlavor != "" {
		if err := setMySQLPreviewDeadline(ctx, timeoutTxn, mysqlFlavor, operationTimeout(req.Operation)); err != nil {
			return response{}, err
		}
	}
	if purpose != exportQuery {
		started = time.Now()
	}
	prepared, err := prepareOn.PrepareContext(ctx, statement)
	if err != nil {
		return response{}, resultError(err)
	}
	defer prepared.Close()
	if purpose == exportQuery {
		result, err := publishRows(ctx, path, engine, format, func(ctx context.Context) (*sql.Rows, error) {
			return prepared.QueryContext(ctx, args...)
		}, rollback)
		return response{Transfer: result}, resultError(err)
	}
	rows, err := prepared.QueryContext(ctx, args...)
	if err != nil {
		return response{}, resultError(err)
	}
	result, err := collectGridWithBudget(rows, engine, maxRows, gridBudget)
	if err != nil {
		return response{}, resultError(err)
	}
	return timedQueryGrid(result, span, started), nil
}

func timedQueryGrid(result *grid, span *querySpan, started time.Time) response {
	elapsed := time.Since(started).Milliseconds()
	return response{Grid: result, SQLSpan: span, QueryElapsedMs: &elapsed}
}

func queryResultError(err error, bound bool) error {
	if err == nil || !bound || errors.Is(err, context.Canceled) || errors.Is(err, context.DeadlineExceeded) ||
		errors.Is(err, errExportPathExists) || errors.Is(err, errJSONLDuplicateNames) {
		return err
	}
	var postgres *pgconn.PgError
	if errors.As(err, &postgres) {
		if postgres.Code == "42P18" || postgres.Code == "42P08" {
			return errors.New("PostgreSQL could not infer a parameter type. Add an explicit SQL cast to the parameter.")
		}
		if len(postgres.Code) == 5 && strings.IndexFunc(postgres.Code, func(r rune) bool { return (r < '0' || r > '9') && (r < 'A' || r > 'Z') }) < 0 {
			return fmt.Errorf("PostgreSQL rejected the parameterized statement (SQLSTATE %s).", postgres.Code)
		}
	}
	var mySQL *mysql.MySQLError
	if errors.As(err, &mySQL) {
		return fmt.Errorf("MySQL rejected the parameterized statement (error %d).", mySQL.Number)
	}
	return errors.New("The parameterized statement failed. Check the SQL, parameter types, and output path if exporting.")
}
