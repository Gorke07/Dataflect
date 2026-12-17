package main

import (
	"context"
	"database/sql"
	"errors"
	"fmt"
	"reflect"
	"strings"
	"testing"
)

func TestNativeDataDigestUsesExactTypedValuesBeyondTheDisplay(t *testing.T) {
	cell := func(kind string, input any) nativeDataCell {
		t.Helper()
		cell, _, err := nativeDataFingerprint(kind, input)
		if err != nil {
			t.Fatalf("%s: %v", kind, err)
		}
		return cell
	}
	head := strings.Repeat("é", 97)
	textA, textB := cell("text", head+"one"), cell("text", head+"two")
	if textA.Digest == textB.Digest || textA.Display != textB.Display ||
		textA.Display.Kind != "truncated" || len(textA.Display.Text) != 195 {
		t.Fatalf("full text fingerprints incorrectly use previews: %+v %+v", textA, textB)
	}
	blobA, blobB := make([]byte, 65), make([]byte, 65)
	blobB[64] = 0xFF
	a, b := cell("binary", blobA), cell("binary", blobB)
	if a.Digest == b.Digest || a.Display != b.Display || a.Display.Kind != "blob" || len(a.Display.Text) != 131 {
		t.Fatalf("BLOB tails ignored or displayed unbounded: %+v %+v", a, b)
	}
	exact := cell("decimal", "9007199254740993.2500")
	if same := cell("decimal", []byte("9007199254740993.25")); same.Digest != exact.Digest || same.Display == exact.Display {
		t.Fatalf("decimal scale changed canonical numeric identity: %+v %+v", exact, same)
	}
	if different := cell("decimal", "9007199254740993.2501"); different.Digest == exact.Digest {
		t.Fatalf("exact decimal precision lost: %+v %+v", exact, different)
	}
	if cell("integer", ^uint64(0)).Digest != cell("integer", "18446744073709551615").Digest ||
		cell("integer", ^uint64(0)).Digest == cell("integer", ^uint64(0)-1).Digest {
		t.Fatal("the maximum unsigned key was lost or rounded")
	}
	displays := []nativeDataCell{cell("text", nil), cell("text", ""), cell("binary", []byte{}), cell("integer", int64(0)), cell("boolean", false)}
	for i, left := range displays {
		for _, right := range displays[i+1:] {
			if left.Digest == right.Digest {
				t.Fatalf("distinct storage values shared a digest: %+v %+v", left, right)
			}
		}
	}
	if escaped := cell("text", "a\x00b"); escaped.Display != (value{Kind: "truncated", Text: "a…"}) ||
		escaped.Digest == cell("text", "a").Digest {
		t.Fatalf("bounded display should not sanitize the equality value: %+v", escaped)
	}
	_, _, err := nativeDataFingerprint("binary", make([]byte, nativeDataMaxCellBytes+1))
	assertNativeDataIssue(t, err, "limit")
}

func TestNativeDataRequiresCompleteDeclaredComparableCompositeKey(t *testing.T) {
	columns := []column{{Name: "id", Type: "int", Nullable: "NO"}, {Name: "note", Type: "text", Nullable: "YES"}, {Name: "tenant", Type: "integer", Nullable: "NO"}}
	declared := []string{"tenant", "id"}
	shape, key, err := nativeDataColumns("mysql", columns, declared)
	if err != nil || !reflect.DeepEqual(key, []int{2, 0}) || shape[0].PrimaryKey != 2 || shape[1].PrimaryKey != 0 || shape[2].PrimaryKey != 1 {
		t.Fatalf("failed to preserve declared key order: shape=%+v key=%v err=%v", shape, key, err)
	}
	for _, unavailable := range [][]string{nil, {"tenant", "missing"}, {"tenant", "tenant"}, {"tenant", "note"}} {
		_, _, err := nativeDataColumns("mysql", columns, unavailable)
		assertNativeDataIssue(t, err, "unsupported_key")
	}
	for _, fieldType := range []string{"double", "json", "geometry"} {
		modified := append([]column(nil), columns...)
		modified[0].Type = fieldType
		_, _, err := nativeDataColumns("mysql", modified, declared)
		assertNativeDataIssue(t, err, "unsupported_key")
	}
	columns[1].Type = "geometry"
	_, _, err = nativeDataColumns("mysql", columns, declared)
	assertNativeDataIssue(t, err, "unsupported_type")
	_, _, err = nativeDataColumns("mysql", make([]column, nativeDataMaxColumns+1), declared)
	assertNativeDataIssue(t, err, "limit")
}

func TestNativeDataSnapshotBudgetRejectsWholeResult(t *testing.T) {
	db, err := sql.Open("dataflect-sqlite", ":memory:")
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	id := nativeDataColumn{Name: "id", DataType: "INTEGER", Kind: "integer", PrimaryKey: 1}
	query := func(ctx context.Context, statement string, columns []nativeDataColumn) (*nativeDataSnapshot, error) {
		t.Helper()
		rows, err := db.QueryContext(ctx, statement)
		if err != nil {
			return nil, err
		}
		defer rows.Close()
		return decodeNativeDataRows(ctx, rows, columns, []int{0})
	}
	primary := []nativeDataColumn{id}
	for _, test := range []struct {
		name, statement, code string
	}{
		{"too many rows", fmt.Sprintf("WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x < %d) SELECT x AS id, 0 FROM n", nativeDataMaxRows+1), "limit"},
		{"server value cap", "SELECT 1 AS id,0 UNION ALL SELECT 2,1", "limit"},
		{"duplicate key", "SELECT 1 AS id, 0 UNION ALL SELECT 1,0", "unsupported_key"},
		{"NULL key", "SELECT 1 AS id, 0 UNION ALL SELECT NULL,0", "unsupported_key"},
	} {
		t.Run(test.name, func(t *testing.T) {
			snapshot, err := query(context.Background(), test.statement, primary)
			assertNativeDataIssue(t, err, test.code)
			if snapshot != nil {
				t.Fatal("failed scan produced a partial result")
			}
		})
	}
	t.Run("actual serialized bytes", func(t *testing.T) {
		columns := []nativeDataColumn{id}
		var selectExpr []string
		for i := 0; i < 40; i++ {
			field := fmt.Sprintf("t%d", i)
			columns = append(columns, nativeDataColumn{Name: field, DataType: "TEXT", Kind: "text"})
			// Quotes are escaped in the wire. The display alone does not
			// account for JSON escaping, names, and per-cell fingerprints.
			selectExpr = append(selectExpr, "replace(printf('%192s',''),' ',char(34)) AS "+field)
		}
		// 3,500 rows fits the row cap, but full fingerprints + previews
		// for this 41-column result exceed the total wire-size cap.
		statement := "WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<3500) " +
			"SELECT x AS id," + strings.Join(selectExpr, ",") + ",0 FROM n"
		result, err := query(context.Background(), statement, columns)
		assertNativeDataIssue(t, err, "limit")
		if result != nil {
			t.Fatal("over-budget snapshots must not include partial rows")
		}
	})
}

func TestNativeDataCancellationIsNeverASuccessfulPartialSnapshot(t *testing.T) {
	db, err := sql.Open("dataflect-sqlite", ":memory:")
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	rows, err := db.QueryContext(ctx, "SELECT 1 AS id,0 UNION ALL SELECT 2,0")
	if err != nil {
		t.Fatal(err)
	}
	defer rows.Close()
	cancel()
	snapshot, err := decodeNativeDataRows(ctx, rows, []nativeDataColumn{{Name: "id", DataType: "INTEGER", Kind: "integer", PrimaryKey: 1}}, []int{0})
	if snapshot != nil || !errors.Is(err, context.Canceled) {
		t.Fatalf("cancelled snapshot: result=%+v error=%v", snapshot, err)
	}
}

func assertNativeDataIssue(t *testing.T, err error, code string) {
	t.Helper()
	var issue *nativeDataIssue
	if !errors.As(err, &issue) || issue.Code != code {
		t.Fatalf("expected native data issue %s, got %v", code, err)
	}
}
