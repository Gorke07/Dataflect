package main

import (
	"bytes"
	"context"
	"database/sql"
	"database/sql/driver"
	"encoding/base64"
	"encoding/csv"
	"encoding/json"
	"errors"
	"reflect"
	"strings"
	"testing"
	"time"
)

func TestSQLServerExportRequiresNativeAndOneApprovedSource(t *testing.T) {
	const prefix = `{"operation":"native-export-jsonl","source":{"engine":"sqlserver","host":"127.0.0.1","port":1433,"database":"fixture","user":"reader","password":"fixture-only","read_only":true}`
	const sqlInput = `,"sql":"SELECT label FROM app.items WHERE id = -17"}`
	const tableInput = `,"object":{"schema":"app","name":"items","kind":"table"},"browse":{"page":0,"filters":[{"column":"label","value":"a_%"}],"sorts":[{"column":"id","descending":true}]}}`
	const boundInput = `,"sql":"SELECT label FROM app.items WHERE id={{key}}","parameters":{"key":{"kind":"integer","text":"42"}}}`
	for _, input := range []string{sqlInput, tableInput, boundInput} {
		if _, err := decodeNativeExportRequest(strings.NewReader(prefix+input), nativeExportJSONL, true); err != nil {
			t.Fatalf("valid native export shape rejected: %v", err)
		}
		var wire bytes.Buffer
		if runDriver([]string{nativeExportJSONL}, strings.NewReader(prefix+input), &wire) != 1 || wire.Len() != 0 {
			t.Fatal("legacy invocation negotiated a SQL Server export")
		}
	}
	for _, input := range []string{
		strings.Replace(tableInput, `"table"`, `"view"`, 1),
		strings.Replace(tableInput, `"page":0`, `"page":1`, 1),
		strings.TrimSuffix(sqlInput, "}") + `,"parameters":{}}`,
		strings.TrimSuffix(tableInput, "}") + `,"parameters":{"key":{"kind":"integer","text":"42"}}}`,
		strings.TrimSuffix(sqlInput, "}") + `,"browse":{}}`,
	} {
		if _, err := decodeNativeExportRequest(strings.NewReader(prefix+input), nativeExportJSONL, true); err == nil {
			t.Fatal("unsupported SQL Server export shape succeeded")
		}
	}
	for _, invalid := range []string{
		`,"sql":"SELECT GETDATE()"}`,
		`,"sql":"SELECT id FROM app.items WHERE id={{key}}"}`,
		`,"sql":"SELECT id FROM app.items WHERE id={{key}}","parameters":{"other":{"kind":"integer","text":"42"}}}`,
		`,"sql":"SELECT id FROM app.items WHERE id>{{key}}","parameters":{"key":{"kind":"null"}}}`,
	} {
		var wire bytes.Buffer
		if err := runNativeExportCLI(t.Context(), nativeExportJSONL, true, strings.NewReader(prefix+invalid), &wire); !errors.Is(err, errSQLServerUnsupportedSelect) || wire.Len() != 0 {
			t.Fatalf("unsupported SQL must not connect or open a stream: %v", err)
		}
	}
}

func TestSQLServerExportBuildsLosslessBoundedProjectionAndFilters(t *testing.T) {
	item := object{Schema: "Sales", Name: "Order]Items", Kind: "table"}
	columns := []sqlServerColumn{
		{name: "id", typeID: 127, key: 1, readable: true},
		{name: "label", typeID: 231, readable: true},
		{name: "payload", typeID: 165, readable: true},
		{name: "amount", typeID: 60, readable: true},
	}
	browse := &remoteBrowse{
		Filters: []remoteBrowseFilter{{Column: "label", Value: "O'Brien_%"}},
		Sorts:   []remoteBrowseSort{{Column: "amount", Descending: true}},
	}
	statement, args, guard, err := buildSQLServerExport(sqlServerSelect{item: item, star: true}, columns, browse)
	if err != nil {
		t.Fatal(err)
	}
	for _, needed := range []string{
		"SELECT TOP (100001)", "FROM [Sales].[Order]]Items] AS [cy_src]", "CONVERT(nvarchar(max),[cy_src].[label])",
		"CONVERT(varbinary(max),[cy_src].[payload])", "CONVERT(decimal(19,4),[cy_src].[amount])", "DATALENGTH(", ">524288", ">2097152",
		"CASE WHEN [cy_guard].[oversized]=0", "[cy_guard].[oversized] AS [__dataflect_export_oversized]",
		"WHERE CHARINDEX(@term0,CONVERT(nvarchar(max),[cy_src].[label]) COLLATE Latin1_General_100_CI_AS_SC)>0",
		"ORDER BY [cy_src].[amount] DESC,[cy_src].[id] ASC",
	} {
		if !strings.Contains(statement, needed) {
			t.Fatalf("missing SQL Server guarded export component %q", needed)
		}
	}
	if strings.Contains(statement, "SUBSTRING(") || strings.Contains(statement, " OFFSET ") || strings.Contains(statement, "O'Brien") ||
		!reflect.DeepEqual(args, []any{sql.Named("term0", "O'Brien_%")}) || !reflect.DeepEqual(guard.names, []string{"id", "label", "payload", "amount"}) {
		t.Fatal("full export shortened a value, paged the rows, interpolated a term, or changed column ordering")
	}
}

func TestSQLServerExportGuardRetainsValuesAndWithholdsFailureTrailer(t *testing.T) {
	const floor = "-1234567890.123401"
	plan, _, err := prepareSQLServerSelect("SELECT * FROM fixture.source WHERE amount >= {{floor}}",
		map[string]queryParameter{"floor": {Kind: "text", Text: floor}})
	if err != nil {
		t.Fatal(err)
	}
	label := "=" + strings.Repeat("çağrı東京", 75)
	blob := append([]byte{'=', 0, 0xff}, bytes.Repeat([]byte{0xf0}, 256)...)
	for _, test := range []struct {
		name       string
		format     exportFormat
		empty      bool
		oversized  bool
		changed    bool
		wrongShape bool
	}{
		{name: "csv", format: exportSpreadsheetCSV}, {name: "jsonl", format: exportJSONL},
		{name: "empty CSV", format: exportSpreadsheetCSV, empty: true}, {name: "empty JSON Lines", format: exportJSONL, empty: true},
		{name: "oversized", format: exportJSONL, oversized: true},
		{name: "changed", format: exportJSONL, changed: true},
		{name: "wrong shape", format: exportSpreadsheetCSV, wrongShape: true},
	} {
		t.Run(test.name, func(t *testing.T) {
			ctx := context.Background()
			selected := plan
			if test.empty {
				selected.top = new(int)
			}
			calls := 0
			instant := time.Unix(1, 0).UTC()
			db := sql.OpenDB(sqlServerStructureMock(func(statement string, args []driver.NamedValue) (driver.Rows, error) {
				calls++
				switch calls {
				case 1, 4:
					if statement != sqlServerSelectLocalTable {
						t.Fatal("expected the exact table witness")
					}
					id := int64(1)
					if calls == 4 && test.changed {
						id++
					}
					return newSQLServerStructureRows(3, []driver.Value{id, instant, instant}), nil
				case 2:
					return newSQLServerStructureRows(6,
						[]driver.Value{"id", int64(127), int64(19), int64(0), int64(1), true},
						[]driver.Value{"label", int64(231), int64(0), int64(0), int64(0), true},
						[]driver.Value{"payload", int64(165), int64(0), int64(0), int64(0), true},
						[]driver.Value{"amount", int64(106), int64(20), int64(6), int64(0), true},
						[]driver.Value{"flag", int64(104), int64(1), int64(0), int64(0), true},
						[]driver.Value{"missing", int64(231), int64(0), int64(0), int64(0), true}), nil
				case 3:
					if len(args) == 0 || args[0].Name != "term0" || args[0].Value != floor ||
						!strings.Contains(statement, "WHERE [cy_src].[amount] >= CONVERT(decimal(20,6),@term0)") ||
						strings.Contains(statement, floor) {
						t.Fatalf("export did not bind the decimal using the catalog precision and scale: %q, %v", statement, args)
					}
					names := []string{"id", "label", "payload", "amount", "flag", "missing", sqlServerExportSentinel}
					if test.wrongShape {
						names[0] = "unexpected"
					}
					values := []driver.Value{int64(9223372036854775807), label, blob, []byte("-1234567890.123400"), true, nil, false}
					rows := [][]driver.Value{values}
					if test.empty {
						if !strings.HasPrefix(statement, "SELECT TOP (@cy_top)") || len(args) != 2 || args[1].Name != "cy_top" || args[1].Value != int64(0) {
							t.Fatal("empty result must execute its typed zero limit")
						}
						rows = nil
					}
					if test.oversized {
						rows = append(rows, []driver.Value{nil, nil, nil, nil, nil, nil, true})
					}
					return sqlServerExportTestRows{sqlServerStructureRows: &sqlServerStructureRows{columns: names, rows: rows},
						types: []string{"BIGINT", "NVARCHAR", "VARBINARY", "DECIMAL", "BIT", "NVARCHAR", "BIT"}}, nil
				}
				return nil, errors.New("unexpected query")
			}))
			defer db.Close()
			var wire bytes.Buffer
			framed := &nativeExportFrames{ctx: ctx, output: &wire}
			count, err := streamSQLServerNativeExport(ctx, db, selected, nil, test.format, framed)
			if test.oversized || test.changed || test.wrongShape {
				expected := errSQLServerExportShape
				if test.oversized {
					expected = errSQLServerExportTooLarge
				}
				if !errors.Is(err, expected) || count != 0 {
					t.Fatalf("unverified stream produced success: count=%d err=%v", count, err)
				}
				if _, _, err := readNativeTestFrames(wire.Bytes(), nil); err == nil {
					t.Fatal("failed stream acquired a success trailer")
				}
				return
			}
			if test.empty {
				if err != nil || count != 0 || framed.finish(count) != nil {
					t.Fatalf("empty stream failed: count=%d err=%v", count, err)
				}
				data, rows, err := readNativeTestFrames(wire.Bytes(), nil)
				var expected string
				if test.format == exportSpreadsheetCSV {
					expected = "id,label,payload,amount,flag,missing\n"
				}
				if err != nil || rows != 0 || string(data) != expected {
					t.Fatalf("empty result published an incorrect export: %q, rows=%d, err=%v", data, rows, err)
				}
				return
			}
			if err != nil || count != 1 {
				t.Fatalf("complete stream did not succeed: count=%d err=%v", count, err)
			}
			if err := framed.finish(count); err != nil {
				t.Fatal(err)
			}
			data, rows, err := readNativeTestFrames(wire.Bytes(), nil)
			if err != nil || rows != 1 || bytes.Contains(data, []byte(sqlServerExportSentinel)) {
				t.Fatal("complete frame shape was invalid or included the sentinel")
			}
			if test.format == exportJSONL {
				var value map[string]any
				decoder := json.NewDecoder(bytes.NewReader(data))
				decoder.UseNumber()
				if err := decoder.Decode(&value); err != nil {
					t.Fatal(err)
				}
				if !reflect.DeepEqual(value, map[string]any{"id": json.Number("9223372036854775807"), "label": label,
					"payload": map[string]any{"$binary": base64.StdEncoding.EncodeToString(blob)}, "amount": json.Number("-1234567890.123400"), "flag": true, "missing": nil}) {
					t.Fatal("JSON Lines lost a SQL Server native value")
				}
			} else {
				records, err := csv.NewReader(bytes.NewReader(data)).ReadAll()
				if err != nil || len(records) != 2 || len(records[1]) != 6 || records[1][0] != "9223372036854775807" ||
					records[1][1] != "'"+label || !strings.HasPrefix(records[1][2], `\B3d00ff`) || records[1][3] != "-1234567890.123400" ||
					records[1][4] != "true" || records[1][5] != csvNull {
					t.Fatal("CSV lost SQL Server values or spreadsheet safety")
				}
			}
		})
	}
}

type sqlServerExportTestRows struct {
	*sqlServerStructureRows
	types []string
}

func (r sqlServerExportTestRows) ColumnTypeDatabaseTypeName(index int) string {
	return r.types[index]
}
