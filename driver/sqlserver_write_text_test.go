package main

import (
	"bytes"
	"database/sql"
	"database/sql/driver"
	"errors"
	"strings"
	"testing"
)

func sqlServerEditTextDocument(values string) string {
	return strings.Replace(sqlServerEditTestBody, `"before":"7","after":"12"`, `"text_values":`+values, 1)
}

func TestSQLServerEditTextStrictWire(t *testing.T) {
	const before = "başlangıç "
	var req request
	document := sqlServerEditTextDocument(`{"before":"başlangıç ","after":""}`)
	if err := decodeRequest(strings.NewReader(document), sqlServerEditReview, &req); err != nil {
		t.Fatal(err)
	}
	req.nativeInvocation = true
	values, ok := validSQLServerEdit(req)
	if !ok || len(values.cells) != 1 || values.cells[0].text == nil || values.cells[0].text.Before == nil || *values.cells[0].text.Before != before || values.cells[0].afterArgument() != "" {
		t.Fatal("review did not preserve exact text, padding and empty-string value")
	}
	for name, text := range map[string]string{
		"missing after":       `{"before":""}`,
		"missing before":      `{"after":""}`,
		"mixed integer":       `{"before":"","after":null},"before":"7","after":"12"`,
		"empty top before":    `{"before":"","after":null},"before":""`,
		"duplicate before":    `{"before":"","before":null,"after":""}`,
		"unknown field":       `{"before":"","after":null,"unknown":true}`,
		"array":               `["","string"]`,
		"null object":         `null`,
		"numeric value":       `{"before":"","after":12}`,
		"nil unchanged":       `{"before":null,"after":null}`,
		"unchanged":           `{"before":"unchanged ","after":"unchanged "}`,
		"embedded NUL":        `{"before":"","after":"a\u0000b"}`,
		"unpaired surrogate":  `{"before":"","after":"\uD800"}`,
		"invalid UTF-8":       `{"before":"","after":"` + string([]byte{0xff}) + `"}`,
		"over UTF-8 byte cap": `{"before":"","after":"` + strings.Repeat("é", sqlServerEditTextLimit/2+1) + `"}`,
	} {
		t.Run(name, func(t *testing.T) {
			var output bytes.Buffer
			if status := runDriver([]string{nativeProtocolFlag, sqlServerEditReview}, strings.NewReader(sqlServerEditTextDocument(text)), &output); status != 0 ||
				output.String() != nativeProtocolBanner+"{\"native_sqlserver_edit_issue\":{\"code\":\"invalid_request\"}}\n" {
				t.Fatal("invalid text wire request did not fail before policy and network")
			}
		})
	}
}

func TestSQLServerEditTextCatalogAndDigestCoverWidthNullAndExactBytes(t *testing.T) {
	var req request
	document := sqlServerEditTextDocument(`{"before":"\uD83D\uDE00 ","after":null}`)
	if err := decodeRequest(strings.NewReader(document), sqlServerEditReview, &req); err != nil {
		t.Fatal(err)
	}
	req.nativeInvocation = true
	values, ok := validSQLServerEdit(req)
	fits := func(kind, width int, nullable bool) bool {
		return values.cells[0].fitColumn(kind, width, 0, 0, nullable)
	}
	if !ok || values.cells[0].afterArgument() != nil || !fits(231, 6, true) || fits(231, 4, true) ||
		fits(231, 6, false) || fits(231, 5, true) || fits(231, -1, true) ||
		fits(231, 8002, true) || fits(239, 6, true) || fits(56, 6, true) {
		t.Fatal("supplementary character, nullability or bounded NVARCHAR catalog validation failed")
	}
	const update = "UPDATE [demo].[data] SET [qty]] --]=@value OUTPUT INSERTED.[id],CONVERT(varbinary(8000),INSERTED.[qty]] --]),INSERTED.[rv] WHERE [id]=@key AND [rv]=@rowversion"
	if statement := sqlServerEditUpdateSQL(req.Object, req.NativeSQLServerEdit); statement != update {
		t.Fatalf("review did not use a bound update and exact text witness: %q", statement)
	}
	if statement := sqlServerEditReadSQL(req.Object, req.NativeSQLServerEdit, true); !strings.Contains(statement,
		"SELECT [id],CONVERT(varbinary(8000),[qty]] --]),[rv] FROM [demo].[data] WITH (TABLOCKX,HOLDLOCK)") {
		t.Fatalf("locked read did not use a binary text witness: %q", statement)
	}
	table := sqlServerEditTable{ID: 42, Created: "create", Modified: "modify", KeyType: 56, ValueType: 231, KeyID: 1, ValueID: 2,
		VersionID: 3, TextWidth: 6, TextNullable: true}
	digest, err := digestSQLServerEdit(req, table, update)
	if err != nil || !validNativeTransferDigest(digest) {
		t.Fatal("text review digest failed")
	}
	changed := *req.NativeSQLServerEdit
	req.NativeSQLServerEdit = &changed
	for name, change := range map[string]func(*sqlServerEditNullableValues, *sqlServerEditTable){
		"padding":     func(text *sqlServerEditNullableValues, _ *sqlServerEditTable) { value := "😀"; text.Before = &value },
		"null":        func(text *sqlServerEditNullableValues, _ *sqlServerEditTable) { value := ""; text.After = &value },
		"width":       func(_ *sqlServerEditNullableValues, proof *sqlServerEditTable) { proof.TextWidth += 2 },
		"nullability": func(_ *sqlServerEditNullableValues, proof *sqlServerEditTable) { proof.TextNullable = false },
	} {
		t.Run(name, func(t *testing.T) {
			text, proof := *values.cells[0].text, table
			change(&text, &proof)
			changed.TextValues = &text
			if actual, err := digestSQLServerEdit(req, proof, update); err != nil || actual == digest {
				t.Fatalf("review digest did not bind exact %s", name)
			}
		})
	}
}

func TestSQLServerEditTextVerifiesExactWitnessThroughDatabaseSQL(t *testing.T) {
	empty, replacement, padded := "", "�", "😀 "
	rowVersion := []byte{0, 0, 0, 0, 0, 0, 0, 42}
	nextVersion := []byte{0, 0, 0, 0, 0, 0, 0, 43}
	paddedUTF16 := []byte{0x3d, 0xd8, 0x00, 0xde, 0x20, 0}
	for _, test := range []struct {
		name     string
		expected *string
		reply    driver.Value
		applied  bool
		valid    bool
	}{
		{"preimage with padding", &padded, paddedUTF16, false, true},
		{"trailing space dropped", &padded, paddedUTF16[:4], false, false},
		{"unpaired surrogate is not replacement character", &replacement, []byte{0, 0xd8}, false, false},
		{"actual replacement character", &replacement, []byte{0xfd, 0xff}, false, true},
		{"unexpected driver string", &padded, padded, false, false},
		{"NULL postimage", nil, nil, true, true},
		{"empty postimage", &empty, []byte{}, true, true},
		{"empty is not NULL", nil, []byte{}, true, false},
		{"NULL is not empty", &empty, nil, true, false},
	} {
		t.Run(test.name, func(t *testing.T) {
			text := sqlServerEditNullableValues{Before: test.expected, After: test.expected}
			values := sqlServerEditValues{key: 1, rowVersion: rowVersion, cells: []sqlServerEditCellValues{{text: &text}}}
			version := rowVersion
			if test.applied {
				version = nextVersion
			}
			db := sql.OpenDB(sqlServerStructureMock(func(_ string, _ []driver.NamedValue) (driver.Rows, error) {
				return newSQLServerStructureRows(3, []driver.Value{int64(1), test.reply, version}), nil
			}))
			defer db.Close()
			err := verifySQLServerEditRow(t.Context(), db, "fixed witness query", values, test.applied)
			if test.valid && err != nil || !test.valid && !errors.Is(err, errSQLServerEditStale) {
				t.Fatalf("exact UTF-16 proof acceptance = %v, want %v (error %v)", err == nil, test.valid, err)
			}
		})
	}
}
