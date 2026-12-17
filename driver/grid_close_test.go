package main

import (
	"context"
	"database/sql"
	"database/sql/driver"
	"errors"
	"io"
	"strings"
	"testing"
)

func TestCollectGridWithBudgetReportsCloseErrors(t *testing.T) {
	late := errors.New("fixture row stream failed during close")
	for _, test := range []struct {
		name       string
		limit      int
		byteLimit  int
		closeError error
	}{
		{name: "row limit", limit: 1, closeError: late},
		{name: "byte limit", limit: 10, byteLimit: 100, closeError: late},
		{name: "clipped success", limit: 1},
	} {
		t.Run(test.name, func(t *testing.T) {
			stream := &gridCloseRows{values: []string{"one", strings.Repeat("x", 1000), "unread"}, closeError: test.closeError}
			database := sql.OpenDB(gridCloseConnector{stream: stream})
			defer database.Close()
			rows, err := database.QueryContext(context.Background(), "fixture")
			if err != nil {
				t.Fatal(err)
			}
			result, err := collectGridWithBudget(rows, "postgres", test.limit, test.byteLimit)
			if test.closeError != nil {
				if !errors.Is(err, test.closeError) || result != nil {
					t.Fatalf("expected only the close error, got grid=%v, err=%v", result, err)
				}
			} else if err != nil || result == nil || !result.MoreRows || len(result.Rows) != 1 || result.Rows[0][0].Text != "one" {
				t.Fatalf("unexpected successful clipped grid=%v, err=%v", result, err)
			}
			if stream.next != 2 || stream.closes != 1 {
				t.Fatalf("expected one sentinel read and one driver close, got reads=%d closes=%d", stream.next, stream.closes)
			}
		})
	}
}

type gridCloseConnector struct{ stream *gridCloseRows }

func (c gridCloseConnector) Connect(context.Context) (driver.Conn, error) {
	return gridCloseConnection{stream: c.stream}, nil
}

func (gridCloseConnector) Driver() driver.Driver { return nil }

type gridCloseConnection struct{ stream *gridCloseRows }

func (gridCloseConnection) Close() error                        { return nil }
func (gridCloseConnection) Prepare(string) (driver.Stmt, error) { return nil, driver.ErrSkip }
func (gridCloseConnection) Begin() (driver.Tx, error)           { return nil, driver.ErrSkip }
func (c gridCloseConnection) QueryContext(context.Context, string, []driver.NamedValue) (driver.Rows, error) {
	return c.stream, nil
}

type gridCloseRows struct {
	values     []string
	closeError error
	next       int
	closes     int
}

func (*gridCloseRows) Columns() []string { return []string{"data"} }

func (r *gridCloseRows) Close() error {
	r.closes++
	return r.closeError
}

func (r *gridCloseRows) Next(values []driver.Value) error {
	if r.next == len(r.values) {
		return io.EOF
	}
	values[0] = r.values[r.next]
	r.next++
	return nil
}
