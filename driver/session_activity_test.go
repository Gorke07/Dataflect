package main

import (
	"context"
	"errors"
	"slices"
	"strconv"
	"strings"
	"testing"

	"github.com/go-sql-driver/mysql"
)

func TestSessionActivityRejectsSQLiteBeforeConnecting(t *testing.T) {
	result, err := execute(context.Background(), request{Operation: "session-activity", Source: source{Engine: "sqlite"}})
	if err == nil || !strings.Contains(err.Error(), "requires a PostgreSQL or MySQL connection") || result.Grid != nil {
		t.Fatalf("unexpected SQLite result %+v: %v", result, err)
	}
}

func TestSessionActivityPerformanceSchemaFallbackIsLimited(t *testing.T) {
	for _, number := range []uint16{1044, 1109, 1142, 1146} {
		if !canFallbackSessionActivity(&mysql.MySQLError{Number: number}) {
			t.Fatalf("did not fall back for MySQL error %d", number)
		}
	}
	for _, err := range []error{
		context.Canceled,
		context.DeadlineExceeded,
		errors.New("transport failure"),
		&mysql.MySQLError{Number: 1064}, // syntax error
		&mysql.MySQLError{Number: 3024}, // query timeout
	} {
		if canFallbackSessionActivity(err) {
			t.Fatalf("unexpected fallback for %v", err)
		}
	}
}

func TestLivePostgresSessionActivity(t *testing.T) {
	config := catalogFixture(t, "postgres", "DATAFLECT_DB_TEST_CATALOG_POSTGRES_PORT", "DATAFLECT_DB_TEST_POSTGRES_PASSWORD")
	checkLiveSessionActivity(t, config, "SELECT pg_catalog.pg_backend_pid()", "postgres")
}

func TestLiveMySQLSessionActivity(t *testing.T) {
	config := catalogFixture(t, "mysql", "DATAFLECT_DB_TEST_CATALOG_MYSQL_PORT", "DATAFLECT_DB_TEST_MYSQL_PASSWORD")
	checkLiveSessionActivity(t, config, "SELECT CONNECTION_ID()", "information_schema")
}

func checkLiveSessionActivity(t *testing.T, config source, sessionIDSQL, otherDatabase string) {
	t.Helper()
	ctx := context.Background()
	id := func(config source, inTransaction bool) string {
		db := catalogConnection(t, config)
		conn, err := db.Conn(ctx)
		if err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() { conn.Close() })
		query := conn.QueryRowContext
		if inTransaction {
			tx, err := conn.BeginTx(ctx, nil)
			if err != nil {
				t.Fatal(err)
			}
			t.Cleanup(func() { tx.Rollback() })
			query = tx.QueryRowContext
		}
		var id string
		if err := query(ctx, sessionIDSQL).Scan(&id); err != nil {
			t.Fatal(err)
		}
		return id
	}
	sameID := id(config, false)
	var transactionID string
	if config.Engine == "postgres" {
		transactionID = id(config, true)
	}
	other := config
	other.Database = otherDatabase
	otherID := id(other, false)
	config.ReadOnly = true
	got := assertExecute(t, request{Operation: "session-activity", Source: config}).Grid
	if got == nil || !slices.Equal(got.Columns, []string{"Session ID", "State", "State age (s)", "Wait / stage"}) ||
		got.HiddenColumns != 0 || got.Rows == nil || len(got.Rows) > sessionActivityLimit ||
		(got.MoreRows && len(got.Rows) != sessionActivityLimit) {
		t.Fatalf("invalid activity grid: %+v", got)
	}
	idleIndex, transactionIndex := -1, -1
	for index, row := range got.Rows {
		if row[0].Text == otherID {
			t.Fatal("session from another database appeared in the activity grid")
		}
		if row[0].Text == sameID {
			idleIndex = index
			age, err := strconv.ParseInt(row[2].Text, 10, 64)
			if err != nil || age < 0 {
				t.Fatalf("invalid state age for a live peer: %+v", row)
			}
		}
		if row[0].Text == transactionID {
			transactionIndex = index
			if row[1].Text != "idle in transaction" {
				t.Fatalf("unexpected open transaction state: %+v", row)
			}
		}
	}
	if idleIndex < 0 {
		t.Fatal("expected the live same-user and same-database peer")
	}
	if config.Engine == "postgres" && (transactionIndex < 0 || transactionIndex >= idleIndex) {
		t.Fatal("expected the open transaction before the idle peer")
	}
}
