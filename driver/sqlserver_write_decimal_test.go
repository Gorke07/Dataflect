package main

import (
	"bytes"
	"database/sql"
	"database/sql/driver"
	"errors"
	"strings"
	"testing"
)

func sqlServerEditDecimalDocument(values string) string {
	return strings.Replace(sqlServerEditTestBody, `"before":"7","after":"12"`, `"decimal_values":`+values, 1)
}

func TestSQLServerEditDecimalStrictWire(t *testing.T) {
	const maxDecimal = "999999999999999999999999999999.99999999"
	var req request
	if err := decodeRequest(strings.NewReader(sqlServerEditDecimalDocument(`{"before":null,"after":"`+maxDecimal+`"}`)), sqlServerEditReview, &req); err != nil {
		t.Fatal(err)
	}
	req.nativeInvocation = true
	values, ok := validSQLServerEdit(req)
	if !ok || len(values.cells) != 1 || values.cells[0].decimal == nil || values.cells[0].decimal.Before != nil || values.cells[0].afterArgument() != maxDecimal ||
		!values.cells[0].fitColumn(106, 17, 38, 8, true) || !values.cells[0].fitColumn(108, 17, 38, 8, true) ||
		values.cells[0].fitColumn(106, 17, 38, 8, false) || values.cells[0].fitColumn(106, 17, 37, 8, true) ||
		values.cells[0].fitColumn(106, 17, 38, 7, true) || values.cells[0].fitColumn(106, 17, 38, 9, true) || values.cells[0].fitColumn(231, 17, 38, 8, true) {
		t.Fatal("exact fixed-scale decimal was not catalog checked or bound as text")
	}
	for name, invalid := range map[string]string{
		"missing after":       `{"before":null}`,
		"missing before":      `{"after":"1.00"}`,
		"mixed integer":       `{"before":null,"after":"1.00"},"before":"7","after":"12"`,
		"mixed text":          `{"before":null,"after":"1.00"},"text_values":{"before":null,"after":"1.00"}`,
		"duplicate before":    `{"before":null,"before":"0.00","after":"1.00"}`,
		"null object":         `null`,
		"JSON number":         `{"before":null,"after":1.00}`,
		"unchanged":           `{"before":"1.00","after":"1.00"}`,
		"two NULLs":           `{"before":null,"after":null}`,
		"empty":               `{"before":null,"after":""}`,
		"plus":                `{"before":null,"after":"+1.00"}`,
		"leading zero":        `{"before":null,"after":"01.00"}`,
		"negative zero":       `{"before":null,"after":"-0.00"}`,
		"missing integer":     `{"before":null,"after":".01"}`,
		"missing fraction":    `{"before":null,"after":"1."}`,
		"Unicode digit":       `{"before":null,"after":"١.00"}`,
		"exponent":            `{"before":null,"after":"1e-3"}`,
		"whitespace":          `{"before":null,"after":"1.00 "}`,
		"over wire precision": `{"before":null,"after":"1` + maxDecimal + `"}`,
	} {
		t.Run(name, func(t *testing.T) {
			var output bytes.Buffer
			if status := runDriver([]string{nativeProtocolFlag, sqlServerEditReview}, strings.NewReader(sqlServerEditDecimalDocument(invalid)), &output); status != 0 ||
				output.String() != nativeProtocolBanner+"{\"native_sqlserver_edit_issue\":{\"code\":\"invalid_request\"}}\n" {
				t.Fatal("invalid decimal was not rejected before policy and network")
			}
		})
	}
}

func TestSQLServerEditDecimalCatalogBoundaries(t *testing.T) {
	for _, test := range []struct {
		value     string
		precision int
		scale     int
		want      bool
	}{
		{"0", 1, 0, true}, {"9", 1, 0, true}, {"-9", 1, 0, true}, {"10", 1, 0, false},
		{"-0", 1, 0, false}, {"0.0", 1, 1, true}, {"-0.1", 1, 1, true}, {"1.0", 1, 1, false},
		{"-0." + strings.Repeat("0", 37) + "1", 38, 38, true},
		{"0." + strings.Repeat("0", 38), 38, 38, true},
		{"1." + strings.Repeat("0", 38), 38, 38, false},
		{"999.12", 5, 2, true}, {"1000.12", 5, 2, false}, {"999.120", 5, 2, false}, {"1.2", 5, 2, false},
		{"0", 0, 0, false}, {"0", 39, 0, false}, {"0", 1, -1, false}, {"0.00", 1, 2, false},
	} {
		nullable := sqlServerEditNullableValues{After: &test.value}
		cell := sqlServerEditCellValues{decimal: &nullable}
		if got := cell.fitColumn(108, 17, test.precision, test.scale, true); got != test.want {
			t.Errorf("%s in numeric(%d,%d): got %t, want %t", test.value, test.precision, test.scale, got, test.want)
		}
	}
}

func TestSQLServerEditDecimalBindsCatalogAndExactWitness(t *testing.T) {
	var req request
	if err := decodeRequest(strings.NewReader(sqlServerEditDecimalDocument(`{"before":"7.00","after":null}`)), sqlServerEditReview, &req); err != nil {
		t.Fatal(err)
	}
	req.nativeInvocation = true
	values, ok := validSQLServerEdit(req)
	if !ok || values.cells[0].afterArgument() != nil {
		t.Fatal("nullable decimal was not bound as SQL NULL")
	}
	const statement = "UPDATE [demo].[data] SET [qty]] --]=@value OUTPUT INSERTED.[id],CONVERT(varchar(82),INSERTED.[qty]] --]),INSERTED.[rv] WHERE [id]=@key AND [rv]=@rowversion"
	if got := sqlServerEditUpdateSQL(req.Object, req.NativeSQLServerEdit); got != statement ||
		!strings.Contains(sqlServerEditReadSQL(req.Object, req.NativeSQLServerEdit, true), "SELECT [id],CONVERT(varchar(82),[qty]] --]),[rv]") {
		t.Fatalf("decimal SQL was not bound with exact varchar witness: %q", got)
	}
	base := sqlServerEditTable{ID: 42, Created: "create", Modified: "modify", KeyType: 56, ValueType: 106, KeyID: 1,
		ValueID: 2, VersionID: 3, DecimalPrecision: 9, DecimalScale: 2, DecimalNullable: true}
	reviewed, err := digestSQLServerEdit(req, base, statement)
	if err != nil || !validNativeTransferDigest(reviewed) {
		t.Fatal("decimal review did not produce a digest")
	}
	for _, proof := range []sqlServerEditTable{
		{DecimalPrecision: 9, DecimalScale: 2, DecimalNullable: false},
		{DecimalPrecision: 9, DecimalScale: 1, DecimalNullable: true},
		{DecimalPrecision: 8, DecimalScale: 2, DecimalNullable: true},
	} {
		changed := base
		changed.DecimalPrecision, changed.DecimalScale, changed.DecimalNullable = proof.DecimalPrecision, proof.DecimalScale, proof.DecimalNullable
		if actual, err := digestSQLServerEdit(req, changed, statement); err != nil || actual == reviewed {
			t.Fatal("decimal review did not bind precision, scale and nullability")
		}
	}
	before := "7.01"
	changed := *req.NativeSQLServerEdit
	changed.DecimalValues = &sqlServerEditNullableValues{Before: &before}
	req.NativeSQLServerEdit = &changed
	if actual, err := digestSQLServerEdit(req, base, statement); err != nil || actual == reviewed {
		t.Fatal("decimal review did not bind its exact value")
	}

	rowVersion := values.rowVersion
	nextVersion := bytes.Clone(rowVersion)
	nextVersion[7]++
	for _, test := range []struct {
		reply   driver.Value
		applied bool
		valid   bool
	}{
		{"7.00", false, true}, {"7.0", false, false}, {float64(7), false, false}, {nil, false, false},
		{nil, true, true}, {"", true, false}, {"0.00", true, false},
	} {
		version := rowVersion
		if test.applied {
			version = nextVersion
		}
		db := sql.OpenDB(sqlServerStructureMock(func(_ string, _ []driver.NamedValue) (driver.Rows, error) {
			return newSQLServerStructureRows(3, []driver.Value{values.key, test.reply, version}), nil
		}))
		err := verifySQLServerEditRow(t.Context(), db, "fixed decimal witness query", values, test.applied)
		_ = db.Close()
		if test.valid && err != nil || !test.valid && !errors.Is(err, errSQLServerEditStale) {
			t.Fatalf("%#v, applied %t: got %v, want valid %t", test.reply, test.applied, err, test.valid)
		}
	}
}
