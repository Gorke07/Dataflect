package main

import (
	"bytes"
	"context"
	"crypto/sha256"
	"database/sql"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"slices"
	"strconv"
	"strings"
	"unicode/utf8"
)

const (
	sqlServerEditReview              = "native-sqlserver-row-review"
	sqlServerEditApply               = "native-sqlserver-row-apply"
	sqlServerEditTextLimit           = 4096
	sqlServerEditDecimalMaxPrecision = 38
	sqlServerEditBatchMax            = 8
	sqlServerEditSingleRequestLimit  = 64 * 1024
	sqlServerEditBatchRequestLimit   = 512 * 1024
)

type sqlServerEditRequest struct {
	Environment      string                       `json:"environment"`
	KeyColumn        string                       `json:"key_column"`
	Column           string                       `json:"column"`
	RowVersionColumn string                       `json:"rowversion_column"`
	Key              string                       `json:"key"`
	Before           string                       `json:"before,omitempty"`
	After            string                       `json:"after,omitempty"`
	RowVersion       string                       `json:"rowversion"`
	Digest           string                       `json:"digest,omitempty"`
	TextValues       *sqlServerEditNullableValues `json:"text_values,omitempty"`
	DecimalValues    *sqlServerEditNullableValues `json:"decimal_values,omitempty"`
	Changes          []sqlServerEditChange        `json:"changes,omitempty"`
}

type sqlServerEditChange struct {
	Column        string                       `json:"column"`
	Before        string                       `json:"before,omitempty"`
	After         string                       `json:"after,omitempty"`
	TextValues    *sqlServerEditNullableValues `json:"text_values,omitempty"`
	DecimalValues *sqlServerEditNullableValues `json:"decimal_values,omitempty"`
}

type sqlServerEditNullableValues struct {
	Before *string `json:"before"`
	After  *string `json:"after"`
}

type sqlServerEditReceipt struct {
	Digest    string `json:"digest,omitempty"`
	Statement string `json:"statement,omitempty"`
	Applied   bool   `json:"applied,omitempty"`
}

type sqlServerEditValues struct {
	key        int64
	rowVersion []byte
	cells      []sqlServerEditCellValues
}

type sqlServerEditCellValues struct {
	before, after int64
	text, decimal *sqlServerEditNullableValues
}

var errSQLServerEditRequest = errors.New("Invalid SQL Server edit request.")
var errSQLServerEditUnsupported = errors.New("SQL Server cannot prove the selected table and columns are eligible for a reviewed edit.")
var errSQLServerEditPrivileges = errors.New("SQL Server cannot verify the required edit and metadata privileges.")
var errSQLServerEditStale = errors.New("The reviewed SQL Server row or table changed.")

func isSQLServerEditOperation(operation string) bool {
	return operation == sqlServerEditReview || operation == sqlServerEditApply
}

func sqlServerEditIssue(code string) response {
	return response{NativeSQLServerEditIssue: &nativeDataIssue{Code: code}, ChangeOutcomeUnknown: code == "commit_unconfirmed"}
}

func decodeSQLServerEditRequest(input io.Reader, req *request) error {
	bounded, err := strictFileExportRequest(input, sqlServerEditBatchRequestLimit)
	if err != nil {
		return err
	}
	data, err := io.ReadAll(bounded)
	if err != nil {
		return err
	}
	err = decodeUniqueJSONObject(data, func(key string, decoder *json.Decoder) error {
		switch key {
		case "operation":
			return decodeRestoreValue(decoder, &req.Operation)
		case "source":
			return decodeSQLServerEditSource(decoder, &req.Source)
		case "object":
			return decodeSQLServerEditFields(decoder, map[string]*string{"schema": &req.Object.Schema, "name": &req.Object.Name, "kind": &req.Object.Kind})
		case "native_sqlserver_edit":
			edit := &sqlServerEditRequest{}
			req.NativeSQLServerEdit = edit
			fields := map[string]*string{
				"environment": &edit.Environment, "key_column": &edit.KeyColumn, "column": &edit.Column, "rowversion_column": &edit.RowVersionColumn,
				"key": &edit.Key, "before": &edit.Before, "after": &edit.After, "rowversion": &edit.RowVersion, "digest": &edit.Digest,
			}
			return decodeSQLServerEditObject(decoder, func(key string, field *json.Decoder) error {
				if key == "changes" {
					return decodeSQLServerEditChanges(field, &edit.Changes)
				}
				return decodeSQLServerEditValueField(key, field, fields, &edit.TextValues, &edit.DecimalValues)
			})
		default:
			return errSQLServerEditRequest
		}
	})
	if err != nil {
		return err
	}
	if len(data) > sqlServerEditSingleRequestLimit && (req.NativeSQLServerEdit == nil || req.NativeSQLServerEdit.Changes == nil) {
		return errSQLServerEditRequest
	}
	return nil
}

func decodeSQLServerEditValueField(key string, field *json.Decoder, fields map[string]*string, text, decimal **sqlServerEditNullableValues) error {
	switch key {
	case "text_values":
		*text = &sqlServerEditNullableValues{}
		return decodeSQLServerEditNullable(field, *text)
	case "decimal_values":
		*decimal = &sqlServerEditNullableValues{}
		return decodeSQLServerEditNullable(field, *decimal)
	default:
		return decodeSQLServerEditString(field, fields[key])
	}
}

func decodeSQLServerEditChanges(decoder *json.Decoder, changes *[]sqlServerEditChange) error {
	if token, err := decoder.Token(); err != nil || token != json.Delim('[') {
		return errSQLServerEditRequest
	}
	for decoder.More() {
		if len(*changes) == sqlServerEditBatchMax {
			return errSQLServerEditRequest
		}
		var change sqlServerEditChange
		fields := map[string]*string{"column": &change.Column, "before": &change.Before, "after": &change.After}
		if err := decodeSQLServerEditObject(decoder, func(key string, field *json.Decoder) error {
			return decodeSQLServerEditValueField(key, field, fields, &change.TextValues, &change.DecimalValues)
		}); err != nil {
			return err
		}
		*changes = append(*changes, change)
	}
	if token, err := decoder.Token(); err != nil || token != json.Delim(']') || len(*changes) < 2 {
		return errSQLServerEditRequest
	}
	return nil
}

func decodeSQLServerEditSource(decoder *json.Decoder, target *source) error {
	var raw json.RawMessage
	if err := decoder.Decode(&raw); err != nil {
		return err
	}
	var fields map[string]json.RawMessage
	if err := json.Unmarshal(raw, &fields); err != nil {
		return err
	}
	if _, explicit := fields["read_only"]; !explicit {
		return errSQLServerEditRequest
	}
	return decodeRestoreSource(json.NewDecoder(bytes.NewReader(raw)), target)
}

func decodeSQLServerEditFields(decoder *json.Decoder, fields map[string]*string) error {
	return decodeSQLServerEditObject(decoder, func(key string, field *json.Decoder) error {
		return decodeSQLServerEditString(field, fields[key])
	})
}

func decodeSQLServerEditObject(decoder *json.Decoder, field func(string, *json.Decoder) error) error {
	var raw json.RawMessage
	if err := decoder.Decode(&raw); err != nil {
		return err
	}
	return decodeUniqueJSONObject(raw, field)
}

func decodeSQLServerEditString(decoder *json.Decoder, destination *string) error {
	if destination == nil {
		return errSQLServerEditRequest
	}
	if err := decodeRestoreValue(decoder, destination); err != nil {
		return err
	}
	if *destination == "" {
		return errSQLServerEditRequest
	}
	return nil
}

func decodeSQLServerEditNullable(decoder *json.Decoder, values *sqlServerEditNullableValues) error {
	var count int
	err := decodeSQLServerEditObject(decoder, func(key string, field *json.Decoder) error {
		var destination **string
		switch key {
		case "before":
			destination = &values.Before
		case "after":
			destination = &values.After
		default:
			return errSQLServerEditRequest
		}
		count++
		return field.Decode(destination)
	})
	if err != nil || count != 2 {
		return errSQLServerEditRequest
	}
	return nil
}

func validSQLServerEdit(req request) (sqlServerEditValues, bool) {
	var values sqlServerEditValues
	edit := req.NativeSQLServerEdit
	apply := req.Operation == sqlServerEditApply
	if !req.nativeInvocation || !isSQLServerEditOperation(req.Operation) || !validSQLServerDirectSource(req.Source) || req.Source.ReadOnly == apply || edit == nil ||
		req.Object.Kind != "table" || !validSQLServerIdentifier(req.Object.Schema) || !validSQLServerIdentifier(req.Object.Name) ||
		edit.Environment != "development" && edit.Environment != "staging" ||
		apply && !validNativeTransferDigest(edit.Digest) || !apply && edit.Digest != "" ||
		!validSQLServerIdentifier(edit.KeyColumn) || !validSQLServerIdentifier(edit.RowVersionColumn) || edit.KeyColumn == edit.RowVersionColumn {
		return values, false
	}
	key, ok := parseSQLServerEditInteger(edit.Key)
	if !ok {
		return values, false
	}
	values.key = key
	changes := edit.cellChanges()
	if edit.Changes != nil {
		if len(changes) < 2 || len(changes) > sqlServerEditBatchMax ||
			edit.Column != "" || edit.Before != "" || edit.After != "" || edit.TextValues != nil || edit.DecimalValues != nil ||
			strings.EqualFold(edit.KeyColumn, edit.RowVersionColumn) {
			return values, false
		}
	}
	for index, change := range changes {
		equalName := func(name string) bool {
			return name == change.Column || edit.Changes != nil && strings.EqualFold(name, change.Column)
		}
		if !validSQLServerIdentifier(change.Column) || equalName(edit.KeyColumn) || equalName(edit.RowVersionColumn) ||
			slices.ContainsFunc(changes[:index], func(previous sqlServerEditChange) bool { return equalName(previous.Column) }) {
			return values, false
		}
		cell, ok := validSQLServerEditCell(change)
		if !ok {
			return values, false
		}
		values.cells = append(values.cells, cell)
	}
	rowVersion, err := hex.DecodeString(edit.RowVersion)
	if err != nil || len(rowVersion) != 8 || hex.EncodeToString(rowVersion) != edit.RowVersion {
		return values, false
	}
	values.rowVersion = rowVersion
	return values, true
}

func (edit *sqlServerEditRequest) cellChanges() []sqlServerEditChange {
	if edit.Changes != nil {
		return edit.Changes
	}
	return []sqlServerEditChange{{Column: edit.Column, Before: edit.Before, After: edit.After, TextValues: edit.TextValues, DecimalValues: edit.DecimalValues}}
}

func validSQLServerEditCell(change sqlServerEditChange) (sqlServerEditCellValues, bool) {
	values := sqlServerEditCellValues{text: change.TextValues, decimal: change.DecimalValues}
	if nullable := values.nullableValues(); nullable != nil {
		before, after := nullable.Before, nullable.After
		if change.Before != "" || change.After != "" || (values.text != nil && values.decimal != nil) ||
			(before == nil && after == nil || before != nil && after != nil && *before == *after) {
			return values, false
		}
		valid := validSQLServerEditText
		if values.decimal != nil {
			valid = validSQLServerEditDecimal
		}
		if !valid(before) || !valid(after) {
			return values, false
		}
	} else {
		before, beforeOK := parseSQLServerEditInteger(change.Before)
		after, afterOK := parseSQLServerEditInteger(change.After)
		if !beforeOK || !afterOK || before == after {
			return values, false
		}
		values.before, values.after = before, after
	}
	return values, true
}

func parseSQLServerEditInteger(value string) (int64, bool) {
	parsed, err := strconv.ParseInt(value, 10, 64)
	return parsed, err == nil && strconv.FormatInt(parsed, 10) == value
}

func validSQLServerEditText(value *string) bool {
	return value == nil || len(*value) <= sqlServerEditTextLimit && utf8.ValidString(*value) && !strings.ContainsRune(*value, 0)
}

func validSQLServerEditDecimal(value *string) bool {
	if value == nil {
		return true
	}
	_, _, ok := sqlServerEditDecimalShape(*value)
	return ok
}

// Return the exact integer digit budget (zero uses no budget) and scale.
// This keeps all 38 decimal digits, without a floating point conversion.
func sqlServerEditDecimalShape(value string) (int, int, bool) {
	if len(value) > sqlServerEditDecimalMaxPrecision+3 {
		return 0, 0, false
	}
	magnitude, negative := strings.CutPrefix(value, "-")
	integer, fraction, dot := strings.Cut(magnitude, ".")
	if len(integer) == 0 || len(integer) > 1 && integer[0] == '0' || dot && len(fraction) == 0 {
		return 0, 0, false
	}
	nonzero := false
	for _, part := range [...]string{integer, fraction} {
		for i := range len(part) {
			digit := part[i]
			if digit < '0' || digit > '9' {
				return 0, 0, false
			}
			nonzero = nonzero || digit != '0'
		}
	}
	whole := len(integer)
	if integer == "0" {
		whole = 0
	}
	return whole, len(fraction), whole+len(fraction) <= sqlServerEditDecimalMaxPrecision && (!negative || nonzero)
}

func executeSQLServerEdit(ctx context.Context, req request) response {
	values, ok := validSQLServerEdit(req)
	if !ok {
		return sqlServerEditIssue("invalid_request")
	}
	if err := checkSQLServerRowWritePolicy(req.Source, req.NativeSQLServerEdit.Environment); err != nil {
		return databasePolicyDeniedResponse()
	}
	session, err := connectVerifiedSQLServer(ctx, req.Source)
	if err != nil {
		return sqlServerEditFailure(ctx, err)
	}
	defer session.close()
	major, _, hasMinor := strings.Cut(session.version, ".")
	version, err := strconv.Atoi(major)
	if err != nil || !hasMinor || version < 16 {
		return sqlServerEditIssue("unsupported")
	}
	if req.Operation == sqlServerEditReview {
		receipt, err := reviewSQLServerEdit(ctx, session.conn, req, values)
		if err != nil {
			return sqlServerEditFailure(ctx, err)
		}
		return response{NativeSQLServerEdit: receipt}
	}
	if err := applySQLServerEdit(ctx, session.conn, req, values); err != nil {
		return sqlServerEditFailure(ctx, err)
	}
	return response{NativeSQLServerEdit: &sqlServerEditReceipt{Applied: true}}
}

func sqlServerEditFailure(ctx context.Context, err error) response {
	var commit *changeCommitError
	switch {
	case errors.As(err, &commit):
		return sqlServerEditIssue("commit_unconfirmed")
	case errors.Is(err, errDatabasePolicyDenied):
		return databasePolicyDeniedResponse()
	case errors.Is(err, context.Canceled), errors.Is(ctx.Err(), context.Canceled):
		return sqlServerEditIssue("cancelled")
	case errors.Is(err, errSQLServerEditStale):
		return sqlServerEditIssue("stale")
	case errors.Is(err, errSQLServerEditUnsupported):
		return sqlServerEditIssue("unsupported")
	case errors.Is(err, errSQLServerEditPrivileges), nativeReadIssueCode(ctx, err) == "permission_denied":
		return sqlServerEditIssue("requires_review_privileges")
	default:
		return sqlServerEditIssue("rejected")
	}
}

func sqlServerEditReadSQL(item object, edit *sqlServerEditRequest, lock bool) string {
	table := sqlServerIdentifier(item.Schema) + "." + sqlServerIdentifier(item.Name)
	if lock {
		table += " WITH (TABLOCKX,HOLDLOCK)"
	}
	key, version := sqlServerIdentifier(edit.KeyColumn), sqlServerIdentifier(edit.RowVersionColumn)
	projection := []string{key}
	for _, change := range edit.cellChanges() {
		projection = append(projection, sqlServerEditWitness(change, sqlServerIdentifier(change.Column)))
	}
	projection = append(projection, version)
	return "SELECT " + strings.Join(projection, ",") +
		" FROM " + table + " WHERE " + sqlServerIdentifier(edit.KeyColumn) + "=@key AND OBJECT_ID(@relation,N'U')=@object_id OPTION (EXPAND VIEWS)"
}

func sqlServerEditUpdateSQL(item object, edit *sqlServerEditRequest) string {
	target := sqlServerIdentifier(item.Schema) + "." + sqlServerIdentifier(item.Name)
	key, version := sqlServerIdentifier(edit.KeyColumn), sqlServerIdentifier(edit.RowVersionColumn)
	var assignments []string
	projection := []string{"INSERTED." + key}
	for index, change := range edit.cellChanges() {
		column := sqlServerIdentifier(change.Column)
		assignments = append(assignments, column+"=@"+edit.valueArgumentName(index))
		projection = append(projection, sqlServerEditWitness(change, "INSERTED."+column))
	}
	projection = append(projection, "INSERTED."+version)
	return "UPDATE " + target + " SET " + strings.Join(assignments, ",") + " OUTPUT " + strings.Join(projection, ",") +
		" WHERE " + key + "=@key AND " + version + "=@rowversion"
}

func (edit *sqlServerEditRequest) valueArgumentName(index int) string {
	if edit.Changes != nil {
		return "value" + strconv.Itoa(index)
	}
	return "value"
}

func sqlServerEditWitness(change sqlServerEditChange, column string) string {
	if change.TextValues != nil {
		// TDS Unicode decoding may replace an invalid stored surrogate.
		// Verify exact UTF-16 code units and distinguish SQL NULL from empty.
		return "CONVERT(varbinary(8000)," + column + ")"
	}
	if change.DecimalValues != nil {
		return "CONVERT(varchar(82)," + column + ")"
	}
	return column
}

func digestSQLServerEdit(req request, table sqlServerEditTable, statement string) (string, error) {
	edit := *req.NativeSQLServerEdit
	edit.Digest = ""
	endpoint := req.Source.withoutCredentials()
	endpoint.ReadOnly = false
	input, err := json.Marshal(struct {
		Source    source
		Trust     [sha256.Size]byte
		Object    object
		Table     sqlServerEditTable
		Operation sqlServerEditRequest
		Statement string
	}{endpoint, sha256.Sum256([]byte(req.Source.CACertificatePEM)), req.Object, table, edit, statement})
	if err != nil {
		return "", err
	}
	digest := sha256.Sum256(append([]byte("codeyard-sqlserver-row-review-v1\x00"), input...))
	return fmt.Sprintf("%x", digest), nil
}

type sqlServerEditQueryer interface {
	queryer
	QueryRowContext(context.Context, string, ...any) *sql.Row
}
