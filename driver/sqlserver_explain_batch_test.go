package main

import (
	"database/sql"
	"errors"
	"math"
	"strings"
	"testing"
)

func TestSQLServerShowplanBatchKeepsIdentifiersAndCompilesTypedOperands(t *testing.T) {
	const guid = "A987FBC9-4BED-3078-CF07-9141BA07C9F3"
	statement := "SELECT [id]] @term0] FROM fixture.items WHERE text = {{text}} AND guid = {{guid}} AND exact >= 0.25 " +
		"ORDER BY [id]] @term0] DESC OFFSET {{skip}} ROWS FETCH NEXT {{take}} ROWS ONLY"
	plan, _, err := prepareSQLServerSelect(statement, map[string]queryParameter{
		"text": {Kind: "text", Text: "'😀';--"}, "guid": {Kind: "text", Text: guid},
		"skip": {Kind: "integer", Text: "2"}, "take": {Kind: "integer", Text: "4"},
	})
	if err != nil {
		t.Fatal(err)
	}
	columns := []sqlServerColumn{
		{name: "id] @term0", typeID: 56, readable: true}, {name: "text", typeID: 231, readable: true},
		{name: "guid", typeID: 36, readable: true}, {name: "exact", typeID: 106, precision: 9, scale: 2, readable: true},
	}
	generated, args, _, _, err := buildSQLServerSelect(plan, columns)
	if err != nil {
		t.Fatal(err)
	}
	batch, err := sqlServerShowplanBatch(generated, args)
	want := "SELECT [id]] @term0] FROM [fixture].[items] AS [cy_src]" +
		" WHERE [cy_src].[text] = CONVERT(nvarchar(7),0x27003dd800de27003b002d002d00)" +
		" AND [cy_src].[guid] = CONVERT(uniqueidentifier,CONVERT(nvarchar(36)," +
		"0x410039003800370046004200430039002d0034004200450044002d0033003000370038002d0043004600300037002d00390031003400310042004100300037004300390046003300))" +
		" AND [cy_src].[exact] >= CONVERT(decimal(9,2),CONVERT(nvarchar(4),0x30002e0032003500))" +
		" ORDER BY [cy_src].[id]] @term0] DESC OFFSET 2 ROWS FETCH NEXT 4 ROWS ONLY OPTION (EXPAND VIEWS)"
	if err != nil || batch != want || strings.Contains(batch, guid) || !strings.Contains(generated, "WHERE [cy_src].[text] = @term0") {
		t.Fatalf("unexpected SHOWPLAN batch: %q (%v)", batch, err)
	}
}

func TestSQLServerShowplanBatchRejectsUnwitnessedTokens(t *testing.T) {
	const prefix = "SELECT TOP (@cy_top) [id] FROM [fixture].[items] WHERE [id] = "
	const suffix = " OPTION (EXPAND VIEWS)"
	top := sql.Named("cy_top", int64(0))
	for _, test := range []struct {
		tail string
		args []any
	}{
		{"@term0", []any{top}},
		{"@term0 OR [id]=@term0", []any{top, sql.Named("term0", int64(1))}},
		{"@term0", []any{top, sql.Named("term0", int64(1)), sql.Named("term0", int64(2))}},
		{"[@term0]", []any{top, sql.Named("term0", int64(1))}},
		{"[@term0]]", []any{top}},
		{"@term0_16", []any{top, sql.Named("term0_16", int64(1))}},
		{"@unpinned", []any{top, sql.Named("unpinned", int64(1))}},
		{"@term0", []any{top, sql.Named("term0", math.Inf(1))}},
		{"@term0", []any{top, sql.Named("term0", []byte{1})}},
		{"@term0", []any{top, sql.Named("term0", nil)}},
		{"1", []any{sql.Named("cy_top", int64(-1))}},
		{"1; SELECT 2", []any{top}},
		{"'uncompiled text'", []any{top}},
		{"1 /* hidden */", []any{top}},
	} {
		if sql, err := sqlServerShowplanBatch(prefix+test.tail+suffix, test.args); sql != "" || !errors.Is(err, errSQLServerUnsupportedSelect) {
			t.Errorf("malformed batch shape %q accepted: %q (%v)", test.tail, sql, err)
		}
	}
	batch, err := sqlServerShowplanBatch(prefix+"@term0"+suffix, []any{top, sql.Named("term0", int64(math.MinInt64))})
	const want = "SELECT TOP (0) [id] FROM [fixture].[items] WHERE [id] = CONVERT(bigint,-9223372036854775808) OPTION (EXPAND VIEWS)"
	if err != nil || batch != want {
		t.Fatalf("TOP or minimum bigint changed: %q (%v)", batch, err)
	}
}

func TestSQLServerShowplanConstantsPreserveTypesAndWidth(t *testing.T) {
	for _, test := range []struct {
		value any
		want  string
	}{
		{"", "CONVERT(nvarchar(1),0x)"},
		{"İ", "CONVERT(nvarchar(1),0x3001)"},
		{strings.Repeat("x", 4001), "CONVERT(nvarchar(max),0x" + strings.Repeat("7800", 4001) + ")"},
		{true, "CONVERT(bit,1)"}, {false, "CONVERT(bit,0)"},
		{float32(1.5), "CONVERT(real,1.5e+00)"}, {float64(-1.5), "CONVERT(float,-1.5e+00)"},
		{float32(math.NaN()), ""}, {math.Inf(-1), ""}, {"\x00", ""}, {"\xff", ""},
	} {
		if got := sqlServerShowplanConstant(sql.Named("term0", test.value)); got != test.want {
			t.Errorf("unexpected %T constant: size=%d, want size=%d", test.value, len(got), len(test.want))
		}
	}
}
