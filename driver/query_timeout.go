package main

import (
	"context"
	"database/sql"
	"errors"
	"fmt"
	"time"

	"github.com/go-sql-driver/mysql"
	"github.com/jackc/pgx/v5/pgconn"
)

var errQueryPreviewTimeLimit = errors.New("The SQL preview reached its time limit.")

func requestedQueryTimeout(req request) (time.Duration, error) {
	if req.QueryTimeoutSeconds == nil {
		return 0, nil
	}
	if req.Operation != "query" && req.Operation != "explain" {
		return 0, errors.New("A query timeout can only be set for SQL previews and estimated plans.")
	}
	seconds := *req.QueryTimeoutSeconds
	if seconds < 1 || seconds > 90 {
		return 0, errors.New("Choose a SQL preview time limit between 1 and 90 seconds.")
	}
	return time.Duration(seconds) * time.Second, nil
}

// queryPreviewTimeLimitError reports a preview stopped by its own limit. Native
// read replies turn the sentinel into a "timeout" issue code that the app
// matches, so they never carry the per-request wording.
func queryPreviewTimeLimitError(req request) error {
	if nativeReadRequest(req) {
		return errQueryPreviewTimeLimit
	}
	return fmt.Errorf("The SQL preview reached its %d-second time limit.", *req.QueryTimeoutSeconds)
}

func queryPreviewTimedOut(parent, budget context.Context, err error) bool {
	if parent.Err() != nil {
		return false
	}
	if errors.Is(context.Cause(budget), errQueryPreviewTimeLimit) || errors.Is(err, errQueryPreviewTimeLimit) {
		return true
	}
	return postgresStatementTimedOut(err)
}

func setMySQLPreviewDeadline(ctx context.Context, tx *sql.Tx, flavor string, fallback time.Duration) error {
	variable := "max_execution_time"
	if flavor == "mariadb" {
		variable = "max_statement_time"
	}
	var current float64
	if err := tx.QueryRowContext(ctx, "SELECT @@session."+variable).Scan(&current); err != nil {
		return err
	}

	budget := fallback
	if deadline, ok := ctx.Deadline(); ok {
		budget = time.Until(deadline)
	}
	if budget <= 0 {
		return context.DeadlineExceeded
	}
	// Give the server time to return a timeout receipt before the client's
	// own deadline closes the connection.
	budget -= min(250*time.Millisecond, budget/10)
	milliseconds := max(int64(1), budget.Milliseconds())
	limit := fmt.Sprintf("%d", milliseconds)
	requested := float64(milliseconds)
	if flavor == "mariadb" {
		limit = fmt.Sprintf("%d.%03d", milliseconds/1000, milliseconds%1000)
		requested /= 1_000
	}
	// Do not replace an account or server's lower session limit with ours.
	if current > 0 && current <= requested {
		return nil
	}
	_, err := tx.ExecContext(ctx, "SET SESSION "+variable+" = "+limit)
	return err
}

func mysqlStatementTimedOut(flavor string, err error) bool {
	var failure *mysql.MySQLError
	if !errors.As(err, &failure) {
		return false
	}
	return flavor == "mysql" && failure.Number == 3024 || flavor == "mariadb" && failure.Number == 1969
}

func postgresStatementTimedOut(err error) bool {
	var postgres *pgconn.PgError
	// SQLSTATE 57014 is also used by pg_cancel_backend and CancelRequest.
	return errors.As(err, &postgres) && postgres.Code == "57014" && postgres.Message == "canceling statement due to statement timeout"
}
