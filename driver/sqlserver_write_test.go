package main

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"io"
	"math"
	"strings"
	"testing"
)

const sqlServerEditTestBody = `{"operation":"native-sqlserver-row-review","source":{"engine":"sqlserver","host":"localhost","port":1433,"database":"fixture","user":"writer","password":"fixture-secret","read_only":true},"object":{"schema":"demo","name":"data","kind":"table"},"native_sqlserver_edit":{"environment":"staging","key_column":"id","column":"qty] --","rowversion_column":"rv","key":"-1","before":"7","after":"12","rowversion":"00000000000ab005"}}`

func TestSQLServerEditStrictWire(t *testing.T) {
	var req request
	if err := decodeRequest(strings.NewReader(sqlServerEditTestBody), sqlServerEditReview, &req); err != nil {
		t.Fatal(err)
	}
	req.nativeInvocation = true
	values, ok := validSQLServerEdit(req)
	if !ok || values.key != -1 || len(values.cells) != 1 || values.cells[0].before != 7 || values.cells[0].after != 12 || len(values.rowVersion) != 8 {
		t.Fatal("strict review could not decode its typed row")
	}
	applyInput := strings.ReplaceAll(strings.Replace(sqlServerEditTestBody, `"read_only":true`, `"read_only":false`, 1), sqlServerEditReview, sqlServerEditApply)
	applyInput = strings.TrimSuffix(applyInput, "}}") + `,"digest":"` + strings.Repeat("a", 64) + `"}}`
	var applyReq request
	if err := decodeRequest(strings.NewReader(applyInput), sqlServerEditApply, &applyReq); err != nil {
		t.Fatal(err)
	}
	applyReq.nativeInvocation = true
	if _, ok := validSQLServerEdit(applyReq); !ok {
		t.Fatal("strict apply could not decode its typed row and digest")
	}
	missingApplyFlag := strings.Replace(applyInput, `,"read_only":false`, "", 1)
	if err := decodeRequest(strings.NewReader(missingApplyFlag), sqlServerEditApply, &request{}); err == nil {
		t.Fatal("apply decoder defaulted omitted read_only to writable")
	}
	for name, input := range map[string]string{
		"missing read_only":   strings.Replace(sqlServerEditTestBody, `,"read_only":true`, "", 1),
		"missing apply flag":  missingApplyFlag,
		"duplicate read_only": strings.Replace(sqlServerEditTestBody, `"read_only":true`, `"read_only":false,"read_only":true`, 1),
		"duplicate cell":      strings.Replace(sqlServerEditTestBody, `"after":"12"`, `"after":"10","after":"12"`, 1),
		"raw SQL":             strings.Replace(sqlServerEditTestBody, `"object":`, `"sql":"SELECT 1","object":`, 1),
		"null integer":        strings.Replace(sqlServerEditTestBody, `"after":"12"`, `"after":null`, 1),
		"JSON integer":        strings.Replace(sqlServerEditTestBody, `"after":"12"`, `"after":12`, 1),
		"noncanonical":        strings.Replace(sqlServerEditTestBody, `"after":"12"`, `"after":"012"`, 1),
		"no change":           strings.Replace(sqlServerEditTestBody, `"after":"12"`, `"after":"7"`, 1),
		"invalid rowversion":  strings.Replace(sqlServerEditTestBody, `00000000000ab005`, `00000000000AB005`, 1),
	} {
		t.Run(name, func(t *testing.T) {
			operation := sqlServerEditReview
			if name == "missing apply flag" {
				operation = sqlServerEditApply
			}
			var output bytes.Buffer
			if status := runDriver([]string{nativeProtocolFlag, operation}, strings.NewReader(input), &output); status != 0 {
				t.Fatalf("runDriver exited %d", status)
			}
			message, present := strings.CutPrefix(output.String(), nativeProtocolBanner)
			var reply response
			if !present || json.Unmarshal([]byte(message), &reply) != nil || reply.NativeSQLServerEditIssue == nil ||
				reply.NativeSQLServerEditIssue.Code != "invalid_request" || reply.ChangeOutcomeUnknown {
				t.Fatal("malformed request was not refused before connecting")
			}
		})
	}
	var output bytes.Buffer
	var legacyInput unexpectedSQLServerEditInput
	if runDriver([]string{sqlServerEditApply}, &legacyInput, &output) != 0 || legacyInput.read ||
		output.String() != "{\"native_sqlserver_edit_issue\":{\"code\":\"invalid_request\"}}\n" {
		t.Fatal("legacy command accessed input or failed to refuse the SQL Server edit")
	}
}

type unexpectedSQLServerEditInput struct{ read bool }

func (i *unexpectedSQLServerEditInput) Read([]byte) (int, error) {
	i.read = true
	return 0, io.EOF
}

func TestSQLServerEditDigestAndIssue(t *testing.T) {
	var req request
	if err := decodeRequest(strings.NewReader(sqlServerEditTestBody), sqlServerEditReview, &req); err != nil {
		t.Fatal(err)
	}
	table := sqlServerEditTable{ID: 42, Created: "2026-01-01", Modified: "2026-01-01", KeyType: 56, ValueType: 56, KeyID: 1, ValueID: 2, VersionID: 3}
	const expectedSQL = "UPDATE [demo].[data] SET [qty]] --]=@value OUTPUT INSERTED.[id],INSERTED.[qty]] --],INSERTED.[rv] WHERE [id]=@key AND [rv]=@rowversion"
	statement := sqlServerEditUpdateSQL(req.Object, req.NativeSQLServerEdit)
	if statement != expectedSQL {
		t.Fatal("review SQL did not bind values and quote the exact identifiers")
	}
	lockedRead := sqlServerEditReadSQL(req.Object, req.NativeSQLServerEdit, true)
	if !strings.Contains(lockedRead, "[demo].[data] WITH (TABLOCKX,HOLDLOCK)") ||
		!strings.Contains(lockedRead, "[id]=@key AND OBJECT_ID(@relation,N'U')=@object_id") {
		t.Fatal("apply did not bind the same reviewed object when locking the row")
	}
	review, err := digestSQLServerEdit(req, table, statement)
	const integerReceiptDigest = "c6ceb578a5ad9071448a33215f5343017b8180acd31036781306a93952a1f90b"
	if err != nil || review != integerReceiptDigest {
		t.Fatalf("integer review digest changed: %q (%v)", review, err)
	}
	req.Source.ReadOnly = false
	req.Operation = sqlServerEditApply
	req.NativeSQLServerEdit.Digest = review
	if apply, err := digestSQLServerEdit(req, table, statement); err != nil || apply != review {
		t.Fatal("unchanged review digest did not match apply")
	}
	for name, change := range map[string]func(*request, *sqlServerEditTable){
		"witness": func(req *request, _ *sqlServerEditTable) { req.NativeSQLServerEdit.RowVersion = "0000000000000001" },
		"value":   func(req *request, _ *sqlServerEditTable) { req.NativeSQLServerEdit.After = "100" },
		"target":  func(req *request, _ *sqlServerEditTable) { req.Object.Name = "other" },
		"trust":   func(req *request, _ *sqlServerEditTable) { req.Source.CACertificatePEM = "other" },
		"layout":  func(_ *request, proof *sqlServerEditTable) { proof.ValueID++ },
	} {
		t.Run(name, func(t *testing.T) {
			changed, proof := req, table
			edit := *req.NativeSQLServerEdit
			changed.NativeSQLServerEdit = &edit
			change(&changed, &proof)
			if digest, err := digestSQLServerEdit(changed, proof, statement); err != nil || digest == review {
				t.Fatal("review digest did not bind the changed input")
			}
		})
	}
	if sqlServerEditIntegerFits(52, math.MaxInt16+1) || sqlServerEditIntegerFits(56, math.MinInt32-1) ||
		!sqlServerEditIntegerFits(127, math.MinInt64) || sqlServerEditIntegerFits(189, 0) {
		t.Fatal("integer catalog width validation is incorrect")
	}
	unknown := sqlServerEditFailure(context.Background(), &changeCommitError{cause: errors.New("fixture-secret")})
	if unknown.NativeSQLServerEditIssue == nil || unknown.NativeSQLServerEditIssue.Code != "commit_unconfirmed" || !unknown.ChangeOutcomeUnknown || unknown.Error != "" {
		t.Fatal("commit ambiguity was not returned as a redacted unknown outcome")
	}
	cancelled := sqlServerEditFailure(context.Background(), context.Canceled)
	if cancelled.NativeSQLServerEditIssue == nil || cancelled.NativeSQLServerEditIssue.Code != "cancelled" || cancelled.ChangeOutcomeUnknown {
		t.Fatal("pre-commit cancellation was not distinguished from commit ambiguity")
	}
}
