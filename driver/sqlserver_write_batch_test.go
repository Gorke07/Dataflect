package main

import (
	"bytes"
	"database/sql"
	"database/sql/driver"
	"errors"
	"fmt"
	"strings"
	"testing"
)

const sqlServerEditThreeChanges = `[{"column":"caption","text_values":{"before":"A ","after":""}},{"column":"qty","before":"7","after":"12"},{"column":"amount]","decimal_values":{"before":"7.00","after":null}}]`

func sqlServerEditBatchDocument(changes string) string {
	input := strings.Replace(sqlServerEditTestBody, `"column":"qty] --",`, "", 1)
	return strings.Replace(input, `"before":"7","after":"12"`, `"changes":`+changes, 1)
}

func testSQLServerEditBatch(t *testing.T, document string) (request, sqlServerEditValues) {
	t.Helper()
	var req request
	if err := decodeRequest(strings.NewReader(document), sqlServerEditReview, &req); err != nil {
		t.Fatal(err)
	}
	req.nativeInvocation = true
	values, ok := validSQLServerEdit(req)
	if !ok {
		t.Fatal("valid batch row request was refused")
	}
	return req, values
}

func TestSQLServerEditBatchWireBoundsAndOrderedSQL(t *testing.T) {
	req, values := testSQLServerEditBatch(t, sqlServerEditBatchDocument(sqlServerEditThreeChanges))
	if len(values.cells) != 3 || values.cells[0].afterArgument() != "" || values.cells[1].afterArgument() != int64(12) ||
		values.cells[2].afterArgument() != nil {
		t.Fatal("ordered cell edits did not bind their exact types")
	}
	const statement = "UPDATE [demo].[data] SET [caption]=@value0,[qty]=@value1,[amount]]]=@value2" +
		" OUTPUT INSERTED.[id],CONVERT(varbinary(8000),INSERTED.[caption]),INSERTED.[qty],CONVERT(varchar(82),INSERTED.[amount]]]),INSERTED.[rv]" +
		" WHERE [id]=@key AND [rv]=@rowversion"
	if got := sqlServerEditUpdateSQL(req.Object, req.NativeSQLServerEdit); got != statement {
		t.Fatalf("expected one ordered and parameterized UPDATE, got %q", got)
	}
	const read = "SELECT [id],CONVERT(varbinary(8000),[caption]),[qty],CONVERT(varchar(82),[amount]]]),[rv] FROM [demo].[data] WITH (TABLOCKX,HOLDLOCK)" +
		" WHERE [id]=@key AND OBJECT_ID(@relation,N'U')=@object_id OPTION (EXPAND VIEWS)"
	if got := sqlServerEditReadSQL(req.Object, req.NativeSQLServerEdit, true); got != read {
		t.Fatalf("single locked preimage did not project all requested values: %q", got)
	}
	const entry = `{"column":"qty","before":"7","after":"12"}`
	const another = `{"column":"other","before":"1","after":"2"}`
	for name, input := range map[string]string{
		"empty":             `[]`,
		"singleton":         `[` + entry + `]`,
		"null":              `null`,
		"null change":       `[` + entry + `,null]`,
		"over limit":        `[` + strings.Repeat(entry+",", sqlServerEditBatchMax) + another + `]`,
		"top-level value":   `[` + entry + `,` + another + `],"before":"7"`,
		"top-level column":  `[` + entry + `,` + another + `],"column":"name"`,
		"mixed child":       `[` + entry + `,{"column":"text","before":"1","text_values":{"before":null,"after":"x"}}]`,
		"child rowversion":  `[` + entry + `,{"column":"text","before":"1","after":"2","rowversion":"00000000000ab005"}]`,
		"duplicate exact":   `[` + entry + `,` + entry + `]`,
		"duplicate folded":  `[` + entry + `,{"column":"QtY","before":"-1","after":"1"}]`,
		"rowversion folded": `[` + entry + `,{"column":"rV","before":"-1","after":"1"}]`,
		"key folded":        `[` + entry + `,{"column":"ID","before":"-1","after":"1"}]`,
		"duplicate field":   `[` + entry + `,{"column":"text","column":"other","before":"1","after":"2"}]`,
	} {
		t.Run(name, func(t *testing.T) {
			var output bytes.Buffer
			status := runDriver([]string{nativeProtocolFlag, sqlServerEditReview}, strings.NewReader(sqlServerEditBatchDocument(input)), &output)
			if status != 0 || output.String() != nativeProtocolBanner+"{\"native_sqlserver_edit_issue\":{\"code\":\"invalid_request\"}}\n" {
				t.Fatal("invalid batch did not stop before policy and network")
			}
		})
	}
	changes := make([]string, sqlServerEditBatchMax)
	// Test valid escaped requests above the old single-cell request ceiling.
	for index := range changes {
		changes[index] = fmt.Sprintf(`{"column":"v%d","text_values":{"before":"%s","after":"%s"}}`, index,
			strings.Repeat(`\u0001`, sqlServerEditTextLimit), strings.Repeat(`\u0002`, sqlServerEditTextLimit))
	}
	document := sqlServerEditBatchDocument("[" + strings.Join(changes, ",") + "]")
	if len(document) <= sqlServerEditSingleRequestLimit {
		t.Fatal("fixture did not cross the single-edit cap")
	}
	_, maximum := testSQLServerEditBatch(t, document)
	if len(maximum.cells) != sqlServerEditBatchMax {
		t.Fatal("batch cell ceiling was not supported")
	}
	legacy := sqlServerEditTestBody + strings.Repeat(" ", sqlServerEditSingleRequestLimit)
	if err := decodeRequest(strings.NewReader(legacy), sqlServerEditReview, &request{}); err == nil {
		t.Fatal("batch cap enlarged legacy single edit requests")
	}
}

func TestSQLServerEditBatchChecksEveryWitnessInOrder(t *testing.T) {
	_, values := testSQLServerEditBatch(t, sqlServerEditBatchDocument(sqlServerEditThreeChanges))
	version := bytes.Clone(values.rowVersion)
	version[7]++
	for _, test := range []struct {
		name    string
		payload []driver.Value
		applied bool
		valid   bool
	}{
		{"preimage", []driver.Value{values.key, []byte{'A', 0, ' ', 0}, int64(7), "7.00", values.rowVersion}, false, true},
		{"wrong final preimage", []driver.Value{values.key, []byte{'A', 0, ' ', 0}, int64(7), "7.01", values.rowVersion}, false, false},
		{"complete postimage", []driver.Value{values.key, []byte{}, int64(12), nil, version}, true, true},
		{"wrong nullable postimage", []driver.Value{values.key, nil, int64(12), nil, version}, true, false},
		{"wrong integer postimage", []driver.Value{values.key, []byte{}, int64(7), nil, version}, true, false},
		{"wrong rowversion", []driver.Value{values.key, []byte{}, int64(12), nil, values.rowVersion}, true, false},
	} {
		t.Run(test.name, func(t *testing.T) {
			db := sql.OpenDB(sqlServerStructureMock(func(_ string, _ []driver.NamedValue) (driver.Rows, error) {
				return newSQLServerStructureRows(len(test.payload), test.payload), nil
			}))
			defer db.Close()
			err := verifySQLServerEditRow(t.Context(), db, "fixed row witness", values, test.applied)
			if test.valid && err != nil || !test.valid && !errors.Is(err, errSQLServerEditStale) {
				t.Fatalf("all-cell witness accepted=%t, want %t (error %v)", err == nil, test.valid, err)
			}
		})
	}
}

func TestSQLServerEditBatchBindsOrderedCatalogProofAndDigest(t *testing.T) {
	req, values := testSQLServerEditBatch(t, sqlServerEditBatchDocument(sqlServerEditThreeChanges))
	// SQL Server may return catalog columns in any order. Bind names rather
	// than embedding them and normalize proofs to the requested cell order.
	cell := func(name string, id, kind, width, precision, scale int64, primary, writable bool) []driver.Value {
		return []driver.Value{name, id, kind, kind, width, precision, scale, !primary && kind != 189, false, true, true, writable, primary, primary}
	}
	writable := true
	db := sql.OpenDB(sqlServerStructureMock(func(statement string, args []driver.NamedValue) (driver.Rows, error) {
		switch statement {
		case sqlServerEditPermissionProof:
			return newSQLServerStructureRows(1, []driver.Value{true}), nil
		case sqlServerEditTableProof:
			return newSQLServerStructureRows(4, []driver.Value{int64(42), "create", "modify", int64(1)}), nil
		}
		if !strings.Contains(statement, "IN (CONVERT(varbinary(256),@key_name),CONVERT(varbinary(256),@version_name),"+
			"CONVERT(varbinary(256),@value_name0),CONVERT(varbinary(256),@value_name1),CONVERT(varbinary(256),@value_name2))") ||
			len(args) != 6 || args[3].Value != "caption" || args[4].Value != "qty" || args[5].Value != "amount]" {
			t.Errorf("edit catalog proof did not bind the exact ordered identifiers: %q, %v", statement, args)
		}
		return newSQLServerStructureRows(14, cell("amount]", 4, 106, 9, 9, 2, false, writable),
			cell("qty", 2, 56, 4, 10, 0, false, true), cell("rv", 5, 189, 8, 0, 0, false, false),
			cell("caption", 3, 231, 24, 0, 0, false, true), cell("id", 1, 56, 4, 10, 0, true, false)), nil
	}))
	defer db.Close()
	first, err := readSQLServerEditTable(t.Context(), db, req, values)
	if err != nil || first.Changes == nil || len(*first.Changes) != 3 ||
		(*first.Changes)[0].TextWidth != 24 || (*first.Changes)[1].ID != 2 || (*first.Changes)[2].DecimalScale != 2 {
		t.Fatalf("ordered batch catalog proof did not match requested columns: %+v (%v)", first, err)
	}
	repeat, err := readSQLServerEditTable(t.Context(), db, req, values)
	if err != nil || !first.matches(repeat) {
		t.Fatal("identical metadata in separately read proofs did not match")
	}
	const statement = "the exact ordered statement"
	digest, err := digestSQLServerEdit(req, first, statement)
	if err != nil || !validNativeTransferDigest(digest) {
		t.Fatal("batch digest was not available")
	}
	(*repeat.Changes)[2].DecimalPrecision++
	if actual, err := digestSQLServerEdit(req, repeat, statement); err != nil || first.matches(repeat) || actual == digest {
		t.Fatal("a later catalog proof change was not bound")
	}
	req.NativeSQLServerEdit.Changes[0], req.NativeSQLServerEdit.Changes[1] = req.NativeSQLServerEdit.Changes[1], req.NativeSQLServerEdit.Changes[0]
	if actual, err := digestSQLServerEdit(req, first, statement); err != nil || actual == digest {
		t.Fatal("batch request order was not bound")
	}
	req.NativeSQLServerEdit.Changes[0], req.NativeSQLServerEdit.Changes[1] = req.NativeSQLServerEdit.Changes[1], req.NativeSQLServerEdit.Changes[0]
	writable = false
	if _, err := readSQLServerEditTable(t.Context(), db, req, values); !errors.Is(err, errSQLServerEditPrivileges) {
		t.Fatalf("grant missing on final cell was not rejected: %v", err)
	}
}
