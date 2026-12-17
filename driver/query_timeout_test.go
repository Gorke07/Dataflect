package main

import (
	"context"
	"crypto/rand"
	"database/sql"
	"errors"
	"os"
	"slices"
	"strconv"
	"strings"
	"testing"
	"time"

	"github.com/jackc/pgx/v5/pgconn"
)

func TestQueryTimeoutValidationBeforeConnection(t *testing.T) {
	var req request
	if err := decodeRequest(strings.NewReader(`{"operation":"query","sql":"SELECT 1","query_timeout_seconds":1}`), "query", &req); err != nil {
		t.Fatal(err)
	}
	if timeout, err := requestedQueryTimeout(req); err != nil || timeout != time.Second {
		t.Fatalf("custom timeout not decoded: %v (%v)", timeout, err)
	}
	max := 90
	req.QueryTimeoutSeconds = &max
	if timeout, err := requestedQueryTimeout(req); err != nil || timeout != 90*time.Second {
		t.Fatalf("maximum custom timeout refused: %v (%v)", timeout, err)
	}
	for _, seconds := range []int{-1, 0, 91} {
		req.QueryTimeoutSeconds = &seconds
		if result, err := execute(context.Background(), req); err == nil || !strings.Contains(err.Error(), "between 1 and 90 seconds") || result.Grid != nil {
			t.Fatalf("invalid timeout reached the connection: %+v (%v)", result, err)
		}
	}
	req.QueryTimeoutSeconds = &max
	for _, op := range []string{"objects", "data", "export-query-csv", "export-query-jsonl"} {
		req.Operation = op
		if result, err := execute(context.Background(), req); err == nil || !strings.Contains(err.Error(), "can only be set for SQL previews") || result.Grid != nil {
			t.Fatalf("%s accepted the preview timeout: %+v (%v)", op, result, err)
		}
	}
}

func TestSQLiteQueryPreviewAppliesCustomDeadlineAndPreservesParentCancellation(t *testing.T) {
	_, req := newSQLiteCheckFixture(t, "CREATE TABLE sample(id INTEGER PRIMARY KEY)")
	const work = "WITH RECURSIVE counter(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM counter) SELECT sum(n) FROM counter"
	const expired = "The SQL preview reached its 1-second time limit."
	seconds := 1
	req.Operation, req.SQL, req.QueryTimeoutSeconds = "query", work, &seconds
	ctx, stop := context.WithTimeout(context.Background(), 8*time.Second)
	defer stop()
	if result, err := execute(ctx, req); err == nil || err.Error() != expired || result.Grid != nil || result.QueryElapsedMs != nil {
		t.Fatalf("custom SQLite timeout was not effective: %+v (%v)", result, err)
	}
	parent, cancel := context.WithCancel(context.Background())
	cancel()
	if result, err := execute(parent, req); !errors.Is(err, context.Canceled) || result.Grid != nil {
		t.Fatalf("manual cancel was relabeled: %+v (%v)", result, err)
	}
	parent, cancel = context.WithTimeout(context.Background(), 20*time.Millisecond)
	defer cancel()
	if result, err := execute(parent, req); !errors.Is(err, context.DeadlineExceeded) || result.Grid != nil {
		t.Fatalf("earlier caller deadline was relabeled: %+v (%v)", result, err)
	}
	req.SQL = "SELECT 1"
	for _, op := range []string{"query", "explain"} {
		req.Operation = op
		if result := assertExecute(t, req); result.Grid == nil || result.QueryElapsedMs == nil {
			t.Fatalf("%s failed to return a successful preview under a custom limit: %+v", op, result)
		}
	}
}

func TestQueryPreviewTimeLimitErrorMatchesReplyKind(t *testing.T) {
	seconds := 2
	for _, tc := range []struct {
		engine   string
		native   bool
		readOnly bool
		want     string
	}{
		{"mysql", true, true, "The SQL preview reached its time limit."},
		{"postgres", true, true, "The SQL preview reached its time limit."},
		{"mysql", false, true, "The SQL preview reached its 2-second time limit."},
		{"mysql", true, false, "The SQL preview reached its 2-second time limit."},
		{"sqlite", true, true, "The SQL preview reached its 2-second time limit."},
	} {
		req := request{Operation: "query", Source: source{Engine: tc.engine, ReadOnly: tc.readOnly}, QueryTimeoutSeconds: &seconds}
		req.nativeInvocation = tc.native
		err := queryPreviewTimeLimitError(req)
		if err.Error() != tc.want || errors.Is(err, errQueryPreviewTimeLimit) != nativeReadRequest(req) {
			t.Errorf("%s native=%v read-only=%v: %v", tc.engine, tc.native, tc.readOnly, err)
		}
		if nativeReadRequest(req) {
			if code := nativeReadIssueCode(context.Background(), err); code != "timeout" {
				t.Errorf("%s native read time limit maps to %q", tc.engine, code)
			}
		}
	}
}

func TestQueryTimeoutDistinguishesPostgresAdminCancellation(t *testing.T) {
	ctx := context.Background()
	for _, tc := range []struct {
		error *pgconn.PgError
		limit bool
	}{
		{&pgconn.PgError{Code: "57014", Message: "canceling statement due to statement timeout"}, true},
		{&pgconn.PgError{Code: "57014", Message: "canceling statement due to user request"}, false},
		{&pgconn.PgError{Code: "55P03", Message: "canceling statement due to lock timeout"}, false},
	} {
		if got := queryPreviewTimedOut(ctx, ctx, tc.error); got != tc.limit {
			t.Errorf("timeout classification for %v = %v", tc.error, got)
		}
	}
}

func TestPostgresQueryTimeoutSetsExactStatementLimitAndKeepsLockTimeout(t *testing.T) {
	config := tlsFixture(t, "postgres", "DATAFLECT_DB_TEST_POSTGRES_PORT")
	seconds := 7
	req := request{
		Operation: "query", Source: config, QueryTimeoutSeconds: &seconds,
		SQL: "SELECT current_setting('statement_timeout'), current_setting('lock_timeout')",
	}
	if result := assertExecute(t, req); len(result.Grid.Rows) != 1 || !slices.Equal(result.Grid.Rows[0], []value{{Kind: "text", Text: "7s"}, {Kind: "text", Text: "5s"}}) {
		t.Fatalf("custom startup timeouts are wrong: %+v", result)
	}
	req.QueryTimeoutSeconds = nil
	if result := assertExecute(t, req); len(result.Grid.Rows) != 1 || !slices.Equal(result.Grid.Rows[0], []value{{Kind: "text", Text: "10s"}, {Kind: "text", Text: "5s"}}) {
		t.Fatalf("default startup timeouts changed: %+v", result)
	}
}

func TestLiveNativeMySQLPreviewDeadline(t *testing.T) {
	owner := catalogFixture(t, "mysql", "DATAFLECT_DB_TEST_CATALOG_MYSQL_PORT", "DATAFLECT_DB_TEST_MYSQL_PASSWORD")
	user := os.Getenv("DATAFLECT_DB_TEST_MYSQL_RELATIONSHIP_READER_USER")
	if user == "" {
		t.Skip("requires the restricted MySQL fixture account")
	}
	reader := owner
	reader.User, reader.Password, reader.ReadOnly = user, os.Getenv("DATAFLECT_DB_TEST_MYSQL_RELATIONSHIP_READER_PASSWORD"), true
	table := quote("mysql", "native_timeout_"+strings.ToLower(rand.Text()))
	db := catalogConnection(t, owner)
	flavor, err := mysqlBackupFlavor(context.Background(), db)
	if err != nil {
		t.Skipf("requires supported MySQL or MariaDB flavor (%v)", err)
	}
	catalogExec(t, db, "CREATE TABLE "+table+" (id INT PRIMARY KEY)", "INSERT INTO "+table+" VALUES (1)")
	t.Cleanup(func() { catalogExec(t, db, "DROP TABLE "+table) })
	grantee := quote("mysql", user) + "@'%'"
	catalogExec(t, db, "GRANT SELECT ON "+table+" TO "+grantee)
	t.Cleanup(func() { catalogExec(t, db, "REVOKE SELECT ON "+table+" FROM "+grantee) })

	variable, unit, lower := "max_execution_time", 1_000.0, "500"
	if flavor == "mariadb" {
		variable, unit, lower = "max_statement_time", 1.0, "0.5"
	}
	seconds := 2
	req := request{Operation: "query", Source: reader, SQL: "SELECT @@session." + variable, QueryTimeoutSeconds: &seconds}
	legacy := assertExecute(t, req)
	req.nativeInvocation = true
	native := assertExecute(t, req)
	before, err := strconv.ParseFloat(legacy.Grid.Rows[0][0].Text, 64)
	if err != nil {
		t.Fatal(err)
	}
	after, err := strconv.ParseFloat(native.Grid.Rows[0][0].Text, 64)
	if err != nil || after <= 0 || after >= float64(seconds)*unit || before > 0 && after > before {
		t.Fatalf("native session timeout %v, legacy session timeout %v (%v)", after, before, err)
	}

	ctx := context.Background()
	readerDB := catalogConnection(t, reader)
	tx, err := readerDB.BeginTx(ctx, &sql.TxOptions{ReadOnly: true})
	if err != nil {
		t.Fatal(err)
	}
	defer tx.Rollback()
	if _, err := tx.ExecContext(ctx, "SET SESSION "+variable+" = "+lower); err != nil {
		t.Fatal(err)
	}
	if err := setMySQLPreviewDeadline(ctx, tx, flavor, 12*time.Second); err != nil {
		t.Fatal(err)
	}
	var sessionLimit float64
	if err := tx.QueryRowContext(ctx, "SELECT @@session."+variable).Scan(&sessionLimit); err != nil || sessionLimit != unit/2 {
		t.Fatalf("changed shorter session limit to %v (%v)", sessionLimit, err)
	}

	req.SQL = "SELECT id FROM " + table + " WHERE SLEEP(8)=0"
	start := time.Now()
	result, err := execute(ctx, req)
	// A native read reports the generic limit; runDriver maps it to a timeout issue.
	if !errors.Is(err, errQueryPreviewTimeLimit) || result.Grid != nil || time.Since(start) > 5*time.Second {
		t.Fatalf("native deadline did not interrupt the server preview within a bounded time: %+v (%v)", result, err)
	}
}
