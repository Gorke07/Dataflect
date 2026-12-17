package main

import (
	"bytes"
	"context"
	"database/sql"
	"encoding/binary"
	"errors"
	"math"
	"slices"
	"strconv"
	"strings"
	"unicode/utf16"
)

type sqlServerEditTable struct {
	ID                        int
	Created, Modified         string
	KeyType, ValueType        int
	KeyID, ValueID, VersionID int
	TextWidth                 int                      `json:",omitempty"`
	TextNullable              bool                     `json:",omitempty"`
	DecimalPrecision          int                      `json:",omitempty"`
	DecimalScale              int                      `json:",omitempty"`
	DecimalNullable           bool                     `json:",omitempty"`
	Changes                   *sqlServerEditBatchProof `json:",omitempty"`
}

type sqlServerEditBatchProof []sqlServerEditCellProof

type sqlServerEditCellProof struct {
	ID, Type         int
	TextWidth        int
	TextNullable     bool
	DecimalPrecision int
	DecimalScale     int
	DecimalNullable  bool
}

func (table sqlServerEditTable) matches(other sqlServerEditTable) bool {
	batch, previous := table.Changes, other.Changes
	table.Changes, other.Changes = nil, nil
	return table == other && (batch == nil && previous == nil || batch != nil && previous != nil && slices.Equal(*batch, *previous))
}

const sqlServerEditPermissionProof = `SELECT CONVERT(bit,CASE WHEN
	HAS_PERMS_BY_NAME(NULL,'DATABASE','VIEW DEFINITION')=1
	AND HAS_PERMS_BY_NAME(N'sys.sql_expression_dependencies','OBJECT','SELECT')=1
	AND NOT EXISTS (SELECT 1 FROM sys.database_permissions AS p
		JOIN sys.user_token AS u ON u.principal_id=p.grantee_principal_id
		WHERE p.state='D' AND p.permission_name IN ('VIEW DEFINITION','VIEW SECURITY DEFINITION','CONTROL'))
	THEN 1 ELSE 0 END)`

const sqlServerEditTableProof = `SELECT o.object_id,CONVERT(varchar(33),o.create_date,126),CONVERT(varchar(33),o.modify_date,126),
	(SELECT COUNT(*) FROM sys.indexes AS i JOIN sys.index_columns AS k ON k.object_id=i.object_id AND k.index_id=i.index_id
	 WHERE i.object_id=o.object_id AND i.is_primary_key=1 AND i.is_disabled=0 AND i.is_hypothetical=0 AND k.key_ordinal>0)
	FROM sys.tables AS o JOIN sys.schemas AS s ON s.schema_id=o.schema_id` + sqlServerUserRelations + sqlServerExactObject + `
	AND DB_ID()>4 AND o.is_external=0 AND o.is_filetable=0 AND o.is_memory_optimized=0 AND o.temporal_type=0
	AND o.ledger_type=0 AND o.is_node=0 AND o.is_edge=0 AND o.is_remote_data_archive_enabled=0
	AND o.is_replicated=0 AND o.is_merge_published=0 AND o.is_sync_tran_subscribed=0 AND o.is_tracked_by_cdc=0
	AND EXISTS (SELECT 1 FROM sys.databases AS d WHERE d.database_id=DB_ID() AND d.is_read_only=0 AND d.delayed_durability<>2)
	AND NOT EXISTS (SELECT 1 FROM sys.computed_columns AS cc WHERE cc.object_id=o.object_id)
	AND NOT EXISTS (SELECT 1 FROM sys.check_constraints AS ck WHERE ck.parent_object_id=o.object_id)
	AND NOT EXISTS (SELECT 1 FROM sys.triggers AS tr WHERE tr.parent_id=o.object_id AND tr.is_disabled=0)
	AND NOT EXISTS (SELECT 1 FROM sys.foreign_keys AS fk WHERE fk.parent_object_id=o.object_id OR fk.referenced_object_id=o.object_id)
	AND NOT EXISTS (SELECT 1 FROM sys.security_predicates AS sp WHERE sp.target_object_id=o.object_id)
	AND NOT EXISTS (SELECT 1 FROM sys.sql_expression_dependencies AS sed WHERE sed.referenced_id=o.object_id AND sed.is_schema_bound_reference=1)`

const sqlServerEditColumnProofBase = `SELECT c.name,c.column_id,c.system_type_id,c.user_type_id,c.max_length,c.precision,c.scale,c.is_nullable,c.is_identity,
	CAST(CASE WHEN c.is_hidden=0 AND c.is_computed=0 AND c.generated_always_type=0 AND c.encryption_type IS NULL AND c.is_masked=0 THEN 1 ELSE 0 END AS bit),
	CAST(CASE WHEN ` + sqlServerSelectPermission + ` THEN 1 ELSE 0 END AS bit),
	CAST(CASE WHEN HAS_PERMS_BY_NAME(QUOTENAME(s.name)+N'.'+QUOTENAME(o.name),'OBJECT','UPDATE',QUOTENAME(c.name),'COLUMN')=1 THEN 1 ELSE 0 END AS bit),
	CAST(CASE WHEN EXISTS (SELECT 1 FROM sys.index_columns AS k JOIN sys.indexes AS i ON i.object_id=k.object_id AND i.index_id=k.index_id
	 WHERE k.object_id=c.object_id AND k.column_id=c.column_id AND k.key_ordinal>0 AND i.is_primary_key=1 AND i.is_disabled=0) THEN 1 ELSE 0 END AS bit),
	CAST(CASE WHEN EXISTS (SELECT 1 FROM sys.index_columns AS k WHERE k.object_id=c.object_id AND k.column_id=c.column_id AND k.index_id>0) THEN 1 ELSE 0 END AS bit)
	FROM sys.objects AS o JOIN sys.schemas AS s ON s.schema_id=o.schema_id JOIN sys.columns AS c ON c.object_id=o.object_id
	WHERE o.object_id=@object_id`

const sqlServerEditColumnProof = sqlServerEditColumnProofBase + ` AND (CONVERT(varbinary(256),c.name)=CONVERT(varbinary(256),@key_name)
	 OR CONVERT(varbinary(256),c.name)=CONVERT(varbinary(256),@value_name)
	 OR CONVERT(varbinary(256),c.name)=CONVERT(varbinary(256),@version_name))`

func sqlServerEditColumnsQuery(edit *sqlServerEditRequest, tableID int) (string, []any) {
	if edit.Changes == nil {
		return sqlServerEditColumnProof, []any{sql.Named("object_id", tableID), sql.Named("key_name", edit.KeyColumn),
			sql.Named("value_name", edit.Column), sql.Named("version_name", edit.RowVersionColumn)}
	}
	predicates := []string{"CONVERT(varbinary(256),@key_name)", "CONVERT(varbinary(256),@version_name)"}
	args := []any{sql.Named("object_id", tableID), sql.Named("key_name", edit.KeyColumn), sql.Named("version_name", edit.RowVersionColumn)}
	for index, change := range edit.Changes {
		parameter := "value_name" + strconv.Itoa(index)
		predicates = append(predicates, "CONVERT(varbinary(256),@"+parameter+")")
		args = append(args, sql.Named(parameter, change.Column))
	}
	return sqlServerEditColumnProofBase + " AND CONVERT(varbinary(256),c.name) IN (" + strings.Join(predicates, ",") + ")", args
}

func readSQLServerEditTable(ctx context.Context, db sqlServerEditQueryer, req request, values sqlServerEditValues) (sqlServerEditTable, error) {
	var table sqlServerEditTable
	var permitted bool
	if err := db.QueryRowContext(ctx, sqlServerEditPermissionProof).Scan(&permitted); err != nil {
		return table, err
	}
	if !permitted {
		return table, errSQLServerEditPrivileges
	}
	var keyCount int
	err := db.QueryRowContext(ctx, sqlServerEditTableProof,
		sql.Named("schema", req.Object.Schema), sql.Named("name", req.Object.Name), sql.Named("kind", "U")).
		Scan(&table.ID, &table.Created, &table.Modified, &keyCount)
	if errors.Is(err, sql.ErrNoRows) {
		return table, errSQLServerEditUnsupported
	}
	if err != nil {
		return table, err
	}
	if table.ID <= 0 || table.Created == "" || table.Modified == "" || keyCount != 1 {
		return table, errSQLServerEditUnsupported
	}
	edit := req.NativeSQLServerEdit
	changes := edit.cellChanges()
	if len(changes) != len(values.cells) {
		return table, errSQLServerEditUnsupported
	}
	slots := make(map[string]int, len(changes))
	for index, change := range changes {
		slots[change.Column] = index
	}
	proofs := make(sqlServerEditBatchProof, len(changes))
	statement, args := sqlServerEditColumnsQuery(edit, table.ID)
	rows, err := db.QueryContext(ctx, statement, args...)
	if err != nil {
		return table, err
	}
	defer rows.Close()
	for rows.Next() {
		var name string
		var columnID, systemType, userType, maxLength, precision, scale int
		var nullable, identity, ordinary, readable, writable, primary, indexed bool
		if err := rows.Scan(&name, &columnID, &systemType, &userType, &maxLength, &precision, &scale, &nullable, &identity, &ordinary, &readable, &writable, &primary, &indexed); err != nil {
			return table, err
		}
		index, editable := slots[name]
		if !readable || editable && !writable {
			return table, errSQLServerEditPrivileges
		}
		if columnID <= 0 || !ordinary || userType != systemType {
			return table, errSQLServerEditUnsupported
		}
		switch name {
		case edit.KeyColumn:
			if table.KeyID != 0 || !primary || nullable || !sqlServerEditIntegerFits(systemType, values.key) {
				return table, errSQLServerEditUnsupported
			}
			table.KeyID, table.KeyType = columnID, systemType
		case edit.RowVersionColumn:
			if table.VersionID != 0 || systemType != 189 || maxLength != 8 || indexed || nullable {
				return table, errSQLServerEditUnsupported
			}
			table.VersionID = columnID
		default:
			if !editable || proofs[index].ID != 0 || identity || indexed {
				return table, errSQLServerEditUnsupported
			}
			cell := values.cells[index]
			if !cell.fitColumn(systemType, maxLength, precision, scale, nullable) {
				return table, errSQLServerEditUnsupported
			}
			proof := sqlServerEditCellProof{ID: columnID, Type: systemType}
			if cell.text != nil {
				proof.TextWidth, proof.TextNullable = maxLength, nullable
			}
			if cell.decimal != nil {
				proof.DecimalPrecision, proof.DecimalScale, proof.DecimalNullable = precision, scale, nullable
			}
			proofs[index] = proof
		}
	}
	if err := rows.Err(); err != nil {
		return table, err
	}
	if table.KeyID == 0 || table.VersionID == 0 ||
		slices.ContainsFunc(proofs, func(proof sqlServerEditCellProof) bool { return proof.ID == 0 }) {
		return table, errSQLServerEditUnsupported
	}
	if edit.Changes != nil {
		table.Changes = &proofs
	} else {
		proof := proofs[0]
		table.ValueID, table.ValueType = proof.ID, proof.Type
		table.TextWidth, table.TextNullable = proof.TextWidth, proof.TextNullable
		table.DecimalPrecision, table.DecimalScale, table.DecimalNullable = proof.DecimalPrecision, proof.DecimalScale, proof.DecimalNullable
	}
	return table, nil
}

func (values sqlServerEditCellValues) fitColumn(systemType, maxLength, precision, scale int, nullable bool) bool {
	switch {
	case values.text != nil:
		return systemType == 231 && maxLength >= 2 && maxLength <= 8000 && maxLength%2 == 0 &&
			sqlServerEditTextFits(values.text.Before, maxLength, nullable) && sqlServerEditTextFits(values.text.After, maxLength, nullable)
	case values.decimal != nil:
		return (systemType == 106 || systemType == 108) && precision >= 1 && precision <= sqlServerEditDecimalMaxPrecision &&
			scale >= 0 && scale <= precision &&
			sqlServerEditDecimalFits(values.decimal.Before, precision, scale, nullable) &&
			sqlServerEditDecimalFits(values.decimal.After, precision, scale, nullable)
	default:
		return sqlServerEditIntegerFits(systemType, values.before) && sqlServerEditIntegerFits(systemType, values.after)
	}
}

func sqlServerEditDecimalFits(value *string, precision, scale int, nullable bool) bool {
	if value == nil {
		return nullable
	}
	whole, fraction, ok := sqlServerEditDecimalShape(*value)
	return ok && fraction == scale && whole <= precision-scale
}

func sqlServerEditTextFits(text *string, byteWidth int, nullable bool) bool {
	if text == nil {
		return nullable
	}
	for _, character := range *text {
		byteWidth -= 2
		if character > '\uffff' {
			byteWidth -= 2
		}
		if byteWidth < 0 {
			return false
		}
	}
	return true
}

func matchesSQLServerEditText(observed any, expected *string) bool {
	if expected == nil {
		return observed == nil
	}
	raw, ok := observed.([]byte)
	// go-mssqldb returns nil for SQL NULL and a non-nil zero-length
	// VARBINARY for empty text. Keep the driver.Value type through Scan.
	if !ok || raw == nil {
		return false
	}
	units := utf16.Encode([]rune(*expected))
	if len(raw) != 2*len(units) {
		return false
	}
	for index, unit := range units {
		if binary.LittleEndian.Uint16(raw[index*2:]) != unit {
			return false
		}
	}
	return true
}

func (values sqlServerEditCellValues) afterArgument() any {
	nullable := values.nullableValues()
	if nullable == nil {
		return values.after
	}
	if nullable.After == nil {
		return nil
	}
	return *nullable.After
}

func (values sqlServerEditCellValues) nullableValues() *sqlServerEditNullableValues {
	if values.text != nil {
		return values.text
	}
	return values.decimal
}

func matchesSQLServerEditDecimal(observed any, expected *string) bool {
	if expected == nil {
		return observed == nil
	}
	decimal, ok := observed.(string)
	return ok && decimal == *expected
}

func sqlServerEditIntegerFits(systemType int, value int64) bool {
	switch systemType {
	case 52:
		return value >= math.MinInt16 && value <= math.MaxInt16
	case 56:
		return value >= math.MinInt32 && value <= math.MaxInt32
	case 127:
		return true
	default:
		return false
	}
}

func readSQLServerEditRow(ctx context.Context, db queryer, req request, table sqlServerEditTable, values sqlServerEditValues, locked bool) error {
	// Bind the reviewed object ID into the reading statement itself. A table/name
	// replacement while acquiring the lock cannot rely on two matching catalog reads.
	relation := sqlServerIdentifier(req.Object.Schema) + "." + sqlServerIdentifier(req.Object.Name)
	return verifySQLServerEditRow(ctx, db, sqlServerEditReadSQL(req.Object, req.NativeSQLServerEdit, locked), values, false,
		sql.Named("key", values.key), sql.Named("relation", relation), sql.Named("object_id", table.ID))
}

func verifySQLServerEditRow(ctx context.Context, db queryer, statement string, values sqlServerEditValues, applied bool, args ...any) error {
	rows, err := db.QueryContext(ctx, statement, args...)
	if err != nil {
		return err
	}
	defer rows.Close()
	if !rows.Next() {
		if err := rows.Err(); err != nil {
			return err
		}
		return errSQLServerEditStale
	}
	var key int64
	var rowVersion []byte
	observed := make([]sqlServerEditCellWitness, len(values.cells))
	destinations := []any{&key}
	for index, cell := range values.cells {
		if cell.nullableValues() != nil {
			destinations = append(destinations, &observed[index].nullable)
		} else {
			destinations = append(destinations, &observed[index].integer)
		}
	}
	destinations = append(destinations, &rowVersion)
	if err := rows.Scan(destinations...); err != nil {
		return err
	}
	if rows.Next() {
		return errSQLServerEditStale
	}
	if rows.NextResultSet() {
		return errSQLServerEditStale
	}
	if err := rows.Err(); err != nil {
		return err
	}
	if err := rows.Close(); err != nil {
		return err
	}
	if key != values.key || len(rowVersion) != 8 || bytes.Equal(rowVersion, values.rowVersion) == applied {
		return errSQLServerEditStale
	}
	for index, cell := range values.cells {
		if !cell.matches(observed[index], applied) {
			return errSQLServerEditStale
		}
	}
	return nil
}

type sqlServerEditCellWitness struct {
	integer  sql.NullInt64
	nullable any
}

func (cell sqlServerEditCellValues) matches(observed sqlServerEditCellWitness, applied bool) bool {
	if nullable := cell.nullableValues(); nullable != nil {
		expected := nullable.Before
		if applied {
			expected = nullable.After
		}
		matches := matchesSQLServerEditText
		if cell.decimal != nil {
			matches = matchesSQLServerEditDecimal
		}
		return matches(observed.nullable, expected)
	}
	expected := cell.before
	if applied {
		expected = cell.after
	}
	return observed.integer.Valid && observed.integer.Int64 == expected
}

func reviewSQLServerEdit(ctx context.Context, conn sqlServerEditQueryer, req request, values sqlServerEditValues) (*sqlServerEditReceipt, error) {
	before, err := readSQLServerEditTable(ctx, conn, req, values)
	if err != nil {
		return nil, err
	}
	if err := readSQLServerEditRow(ctx, conn, req, before, values, false); err != nil {
		return nil, err
	}
	after, err := readSQLServerEditTable(ctx, conn, req, values)
	if err != nil {
		return nil, err
	}
	if !before.matches(after) {
		return nil, errSQLServerEditStale
	}
	statement := sqlServerEditUpdateSQL(req.Object, req.NativeSQLServerEdit)
	digest, err := digestSQLServerEdit(req, after, statement)
	if err != nil {
		return nil, err
	}
	return &sqlServerEditReceipt{Digest: digest, Statement: statement}, nil
}

func applySQLServerEdit(ctx context.Context, conn *sql.Conn, req request, values sqlServerEditValues) error {
	if _, err := conn.ExecContext(ctx, "SET XACT_ABORT ON; SET LOCK_TIMEOUT 4000"); err != nil {
		return err
	}
	tx, err := conn.BeginTx(ctx, &sql.TxOptions{Isolation: sql.LevelSerializable})
	if err != nil {
		return err
	}
	defer tx.Rollback()
	before, err := readSQLServerEditTable(ctx, tx, req, values)
	if err != nil {
		return err
	}
	if err := readSQLServerEditRow(ctx, tx, req, before, values, true); err != nil {
		return err
	}
	locked, err := readSQLServerEditTable(ctx, tx, req, values)
	if err != nil {
		return err
	}
	statement := sqlServerEditUpdateSQL(req.Object, req.NativeSQLServerEdit)
	digest, err := digestSQLServerEdit(req, locked, statement)
	if err != nil {
		return err
	}
	if !before.matches(locked) || digest != req.NativeSQLServerEdit.Digest {
		return errSQLServerEditStale
	}
	if err := checkSQLServerRowWritePolicy(req.Source, req.NativeSQLServerEdit.Environment); err != nil {
		return err
	}
	args := make([]any, 0, len(values.cells)+2)
	for index, cell := range values.cells {
		args = append(args, sql.Named(req.NativeSQLServerEdit.valueArgumentName(index), cell.afterArgument()))
	}
	args = append(args, sql.Named("key", values.key), sql.Named("rowversion", values.rowVersion))
	if err := verifySQLServerEditRow(ctx, tx, statement, values, true, args...); err != nil {
		return err
	}
	// OUTPUT may emit a row even if SQL Server aborts the statement or transaction.
	// Require an active outer transaction before submitting COMMIT.
	var committable bool
	if err := tx.QueryRowContext(ctx, "SELECT CONVERT(bit,CASE WHEN XACT_STATE()=1 AND @@TRANCOUNT=1 THEN 1 ELSE 0 END)").Scan(&committable); err != nil {
		return err
	}
	if !committable {
		return errSQLServerEditStale
	}
	if err := checkSQLServerRowWritePolicy(req.Source, req.NativeSQLServerEdit.Environment); err != nil {
		return err
	}
	if err := ctx.Err(); err != nil {
		return err
	}
	if err := tx.Commit(); err != nil {
		return &changeCommitError{cause: err}
	}
	return nil
}
