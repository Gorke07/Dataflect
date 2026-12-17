package main

import (
	"context"
	"database/sql"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"math"
	"os"
	"os/signal"
	"strconv"
	"strings"
	"syscall"
	"time"
	"unicode/utf8"
)

const (
	pageSize    = 50
	queryLimit  = 200
	columnLimit = 32
	objectLimit = 1000

	capabilitiesArgument = "--capabilities"
	// Version 32 adds native SQL Server foreign-key diagrams.
	nativeProtocolVersion = "32"
	capabilitiesReply     = "{\"component\":\"dataflect-database-driver\",\"native_protocol\":" + nativeProtocolVersion + "}\n"
	nativeProtocolPrefix  = "--native-protocol"
	nativeProtocolFlag    = nativeProtocolPrefix + "=" + nativeProtocolVersion
	nativeProtocolBanner  = "dataflect-database-driver native-protocol=" + nativeProtocolVersion + "\n"
)

type request struct {
	nativeInvocation     bool
	queryScriptProgress  io.Writer
	browseSearch         string
	WriteEnvironment     *string                    `json:"write_environment,omitempty"`
	NativeSQLWrite       *nativeSQLWriteRequest     `json:"native_sql_write,omitempty"`
	NativeSQLServerEdit  *sqlServerEditRequest      `json:"native_sqlserver_edit,omitempty"`
	NativeMigration      *nativeMigrationRequest    `json:"native_migration,omitempty"`
	NativeDataTransfer   *nativeDataTransferRequest `json:"native_data_transfer,omitempty"`
	NativeDataScan       *nativeDataScanRequest     `json:"native_data_scan,omitempty"`
	NativeDataProbe      *nativeDataProbeRequest    `json:"native_data_probe,omitempty"`
	NativeImport         *nativeImportInput         `json:"native_import,omitempty"`
	Transfer             transferRequest            `json:"transfer"`
	Filters              []filter                   `json:"filters"`
	Sorts                []dataSort                 `json:"sorts"`
	Browse               *remoteBrowse              `json:"browse,omitempty"`
	SelectColumns        []string                   `json:"select_columns,omitempty"`
	Source               source                     `json:"source"`
	Operation            string                     `json:"operation"`
	Object               object                     `json:"object"`
	IndexName            *string                    `json:"index_name,omitempty"`
	TriggerName          *string                    `json:"trigger_name,omitempty"`
	SchemaName           *string                    `json:"schema_name,omitempty"`
	ObjectSearch         objectSearch               `json:"object_search"`
	Page                 int                        `json:"page"`
	SQL                  string                     `json:"sql"`
	SQLScript            []querySpan                `json:"sql_script,omitempty"`
	SQLCursor            *int                       `json:"sql_cursor,omitempty"`
	SQLSpan              *querySpan                 `json:"sql_span,omitempty"`
	QueryTimeoutSeconds  *int                       `json:"query_timeout_seconds,omitempty"`
	QueryRowLimit        *int                       `json:"query_row_limit,omitempty"`
	QueryBundle          *queryBundle               `json:"query_bundle,omitempty"`
	PreviewCSV           *queryPreviewCSV           `json:"preview_csv,omitempty"`
	ConnectionTemplate   *connectionTemplate        `json:"connection_template,omitempty"`
	Parameters           map[string]queryParameter  `json:"parameters,omitempty"`
	Changes              []change                   `json:"changes"`
	NativeReview         *string                    `json:"native_review,omitempty"`
	ReviewedChangeDigest string                     `json:"reviewed_change_digest"`
	Migration            []migrationStep            `json:"migration"`
	Row                  map[string]value           `json:"row"`
	Field                string                     `json:"field"`
	FieldKind            string                     `json:"field_kind"`
}

type object struct {
	Schema string `json:"schema"`
	Name   string `json:"name"`
	Kind   string `json:"kind"`
}

type grid struct {
	Columns       []string  `json:"columns"`
	Rows          [][]value `json:"rows"`
	MoreRows      bool      `json:"more_rows"`
	HiddenColumns int       `json:"hidden_columns"`
}

type value struct {
	Kind string `json:"kind"`
	Text string `json:"text"`
}

type response struct {
	SQLDiagnosis             *sqlDiagnosis             `json:"sql_diagnosis,omitempty"`
	PolicyDenied             bool                      `json:"policy_denied,omitempty"`
	SSHIssue                 *sshIssue                 `json:"ssh_issue,omitempty"`
	NativeSQLWrite           *nativeSQLWriteReceipt    `json:"native_sql_write,omitempty"`
	NativeSQLServerEdit      *sqlServerEditReceipt     `json:"native_sqlserver_edit,omitempty"`
	NativeSQLServerEditIssue *nativeDataIssue          `json:"native_sqlserver_edit_issue,omitempty"`
	NativeMigration          *nativeMigrationReceipt   `json:"native_migration,omitempty"`
	NativeMigrationIssue     *nativeDataIssue          `json:"native_migration_issue,omitempty"`
	NativeSQLWriteIssue      *nativeDataIssue          `json:"native_sql_write_issue,omitempty"`
	NativeDataTransfer       *nativeDataTransferResult `json:"native_data_transfer,omitempty"`
	NativeDataTransferIssue  *nativeDataIssue          `json:"native_data_transfer_issue,omitempty"`
	NativeDataSnapshot       *nativeDataSnapshot       `json:"native_data_snapshot,omitempty"`
	NativeDataScan           *nativeDataScan           `json:"native_data_scan,omitempty"`
	NativeDataProbe          *nativeDataProbe          `json:"native_data_probe,omitempty"`
	NativeDataIssue          *nativeDataIssue          `json:"native_data_issue,omitempty"`
	Backup                   *backupResult             `json:"backup,omitempty"`
	NativeImport             *nativeImportReceipt      `json:"native_import,omitempty"`
	NativeImportIssue        *nativeImportIssue        `json:"native_import_issue,omitempty"`
	Transfer                 *transferResult           `json:"transfer,omitempty"`
	SchemaNames              *[]string                 `json:"schema_names,omitempty"`
	Snapshot                 *catalogSnapshot          `json:"snapshot,omitempty"`
	SQLCatalog               *sqlCatalog               `json:"sql_catalog,omitempty"`
	Structure                *relationStructure        `json:"structure,omitempty"`
	Updates                  []update                  `json:"updates,omitempty"`
	Editable                 bool                      `json:"editable,omitempty"`
	HasPrimaryKey            *bool                     `json:"has_primary_key,omitempty"`
	ChangeDigest             string                    `json:"change_digest,omitempty"`
	ChangeOutcomeUnknown     bool                      `json:"change_outcome_unknown,omitempty"`
	Objects                  []object                  `json:"objects,omitempty"`
	MoreObjects              bool                      `json:"more_objects,omitempty"`
	ProfileVerified          bool                      `json:"profile_verified,omitempty"`
	Grid                     *grid                     `json:"grid,omitempty"`
	QueryScript              []nativeQueryScriptResult `json:"query_script,omitempty"`
	NativeReadIssue          *nativeReadIssue          `json:"native_read_issue,omitempty"`
	QueryScriptIssue         *nativeQueryScriptIssue   `json:"query_script_issue,omitempty"`
	QueryElapsedMs           *int64                    `json:"query_elapsed_ms,omitempty"`
	RowCount                 *int64                    `json:"row_count,omitempty"`
	RequiredParameters       []string                  `json:"required_parameters,omitempty"`
	SQLSpan                  *querySpan                `json:"sql_span,omitempty"`
	Definition               string                    `json:"definition,omitempty"`
	SelectDraft              string                    `json:"select_draft,omitempty"`
	Error                    string                    `json:"error,omitempty"`
	MigrationValidated       int                       `json:"migration_validated,omitempty"`
	RowInspection            *rowInspection            `json:"row_inspection,omitempty"`
	FieldExport              *fieldExport              `json:"field_export,omitempty"`
}

func main() {
	if status := runDriver(os.Args[1:], os.Stdin, os.Stdout); status != 0 {
		os.Exit(status)
	}
}

func runDriver(args []string, input io.Reader, output io.Writer) int {
	return runDriverWithStderr(args, input, output, os.Stderr)
}

func runDriverWithStderr(args []string, input io.Reader, output, stderr io.Writer) int {
	ctx := context.Background()
	nativeInvocation := false
	if len(args) > 0 {
		switch {
		case strings.HasPrefix(args[0], databaseWritePolicyDiagnostic):
			return runDatabaseWritePolicyDiagnostic(args, input, output, currentDatabasePolicy)
		case strings.HasPrefix(args[0], recoveryToolsDiagnostic):
			return runRecoveryToolsDiagnostic(args, output)
		case strings.HasPrefix(args[0], capabilitiesArgument):
			if len(args) != 1 || args[0] != capabilitiesArgument || writeDriverHeader(output, capabilitiesReply) != nil {
				return 1
			}
			return 0
		case strings.HasPrefix(args[0], nativeProtocolPrefix):
			if len(args) != 2 || args[0] != nativeProtocolFlag || !nativeOperationName(args[1]) {
				return 1
			}
			if isServerRecoveryCLI(args[1]) {
				return runServerRecoveryCLI(args[1], true, input, output)
			}
			if args[1] == "query" || args[1] == "explain" || isNativeExportOperation(args[1]) {
				cancellation, stop, err := newRecoveryCancellation(ctx)
				if err != nil {
					return 1
				}
				defer stop()
				ctx = cancellation
			}
			// stdout is an unbuffered pipe or file in main. The write must finish
			// before the dispatch below can start reading a request.
			if writeDriverHeader(output, nativeProtocolBanner) != nil {
				return 1
			}
			if recoveryEventNegotiated(ctx) {
				if writeDriverHeader(output, recoveryCancellationAcknowledgement) != nil {
					return 1
				}
				reader, stop := cancellableRecoveryInput(ctx, input)
				defer stop()
				input = reader
			}
			nativeInvocation = true
			args = args[1:]
		}
	}
	if len(args) > 0 && isServerRecoveryCLI(args[0]) {
		if len(args) != 1 {
			return 1
		}
		return runServerRecoveryCLI(args[0], false, input, output)
	}
	if len(args) > 0 && isNativeExportOperation(args[0]) {
		if len(args) != 1 {
			return 1
		}
		if err := runNativeExportCLI(ctx, args[0], nativeInvocation, input, output); err != nil {
			if nativeInvocation && errors.Is(err, errMySQLExportTimeZone) {
				return nativeExportTimeZoneExit
			}
			return 1
		}
		return 0
	}
	if len(args) == 1 && !nativeInvocation && isSQLServerEditOperation(args[0]) {
		_ = json.NewEncoder(output).Encode(sqlServerEditIssue("invalid_request"))
		return 0
	}
	var req request
	var decodeErr error
	if len(args) == 1 {
		decodeErr = decodeRequest(input, args[0], &req)
	}
	if recoveryEventNegotiated(ctx) {
		if err := ctx.Err(); err != nil {
			if json.NewEncoder(output).Encode(response{NativeReadIssue: &nativeReadIssue{Code: nativeReadIssueCode(ctx, err)}}) != nil {
				return 1
			}
			return 0
		}
		// The operation is known before the preamble, but the engine is only
		// known after reading stdin. Never dispatch other queries with this event.
		if req.Source.Engine != "sqlserver" || !req.Source.ReadOnly {
			decodeErr = errSQLServerRequest
		}
	}
	if len(args) != 1 || decodeErr != nil || args[0] != req.Operation {
		result := response{Error: "Invalid database request."}
		if len(args) > 0 {
			if isSQLServerEditOperation(args[0]) {
				result = sqlServerEditIssue("invalid_request")
			} else if args[0] == nativeQueryScriptOperation {
				result = queryScriptIssue("invalid_request", 0)
			} else if isNativeSQLWrite(args[0]) {
				code := "invalid_request"
				if errors.Is(decodeErr, errInvalidNativeSQLWriteParameters) {
					code = "invalid_parameters"
				}
				result = nativeSQLWriteIssueResponse(code)
			} else if isNativeMigration(args[0]) {
				result = nativeMigrationIssueResponse("invalid_request")
			} else if isNativeImportOperation(args[0]) {
				result = nativeImportIssueResponse("invalid_request")
			} else if args[0] == nativeDataTransferOperation {
				result = nativeDataTransferIssueResponse("invalid_request")
			} else if args[0] == nativeDataOperation || args[0] == nativeDataScanOperation || args[0] == nativeDataProbeOperation {
				result = nativeDataIssueResponse("invalid_request")
			}
		}
		_ = json.NewEncoder(output).Encode(result)
		return 0
	}

	req.nativeInvocation = nativeInvocation
	if nativeInvocation && req.Operation == nativeQueryScriptOperation && os.Getenv(queryScriptProgressEnv) == "1" {
		req.queryScriptProgress = stderr
	}
	if ((req.Source.Engine == "postgres" || req.Source.Engine == "sqlserver") && req.Source.ReadOnly) || req.Source.SSHBastion != "" || isNativeMigration(req.Operation) || isSQLServerEditOperation(req.Operation) ||
		req.Operation == nativeDataScanOperation || req.Operation == nativeDataProbeOperation || req.Operation == nativeQueryScriptOperation ||
		(req.NativeDataTransfer != nil && req.NativeDataTransfer.Source.SSHBastion != "") {
		// Give the companion a chance to cancel active server work and close
		// any SSH subprocess before the application escalates to a hard kill.
		var stopSignal context.CancelFunc
		ctx, stopSignal = signal.NotifyContext(ctx, syscall.SIGTERM)
		defer stopSignal()
	}
	if req.QueryTimeoutSeconds == nil && req.Operation != nativeQueryScriptOperation {
		var stop context.CancelFunc
		ctx, stop = context.WithTimeout(ctx, operationTimeout(req.Operation))
		defer stop()
	}
	result, err := execute(ctx, req)
	if recoveryEventNegotiated(ctx) && ctx.Err() != nil {
		err = ctx.Err()
	}
	if err != nil {
		var issue *sshIssue
		if errors.Is(err, errDatabasePolicyDenied) && !result.ChangeOutcomeUnknown {
			result = databasePolicyDeniedResponse()
		} else if errors.As(err, &issue) && !result.ChangeOutcomeUnknown {
			result = response{Error: issue.Error(), SSHIssue: issue}
		} else if nativeReadRequest(req) {
			result = response{NativeReadIssue: &nativeReadIssue{Code: nativeReadIssueCode(ctx, err)}}
		} else {
			result = response{Error: redact(err.Error(), req.Source.Password), ChangeOutcomeUnknown: result.ChangeOutcomeUnknown}
		}
	}
	if err := json.NewEncoder(output).Encode(result); err != nil {
		return 1
	}
	return 0
}

func writeDriverHeader(output io.Writer, header string) error {
	n, err := io.WriteString(output, header)
	if err == nil && n != len(header) {
		return io.ErrShortWrite
	}
	return err
}

func nativeOperationName(operation string) bool {
	if operation == nativePostgresRestoreCLI || operation == nativeMySQLRestoreCLI {
		return true
	}
	if operation == "" || operation[0] < 'a' || operation[0] > 'z' {
		return false
	}
	for i := 1; i < len(operation); i++ {
		ch := operation[i]
		if (ch < 'a' || ch > 'z') && (ch < '0' || ch > '9') && ch != '-' {
			return false
		}
	}
	return true
}

func decodeRequest(input io.Reader, operation string, req *request) error {
	byteLimit := 512 * 1024
	if operation == diagnoseQuery {
		return decodeSQLDiagnosis(input, byteLimit, req)
	}
	if operation == "query" || operation == "explain" {
		return decodeQueryRequest(input, byteLimit, req)
	}
	if isSQLServerEditOperation(operation) {
		return decodeSQLServerEditRequest(input, req)
	}
	if operation == nativeQueryScriptOperation {
		return decodeNativeQueryScript(input, byteLimit, req)
	}
	if isNativeSQLWrite(operation) {
		return decodeNativeSQLWriteRequest(input, byteLimit, req)
	}
	switch operation {
	case nativeDataTransferOperation:
		byteLimit = 2 << 20
	case nativeImportInspect, nativeImportPreview, nativeImportApply:
		byteLimit = nativeImportRequestLimit
	case "export-query-bundle":
		byteLimit = queryBundleRequestLimit
	case "export-query-preview-csv":
		byteLimit = queryPreviewCSVRequestLimit
	case "export-connection-template":
		byteLimit = connectionTemplateRequestLimit
	}
	switch operation {
	case nativeMigrationReview, nativeMigrationApply, nativeDataTransferOperation, nativeDataOperation, nativeDataScanOperation, nativeDataProbeOperation, nativeImportInspect, nativeImportPreview, nativeImportApply, "export-sql-file", "export-query-bundle", "export-query-preview-csv", "export-connection-template":
		strict, err := strictFileExportRequest(input, byteLimit)
		if err != nil {
			return err
		}
		input = strict
	}
	decoder := json.NewDecoder(io.LimitReader(input, int64(byteLimit)))
	decoder.DisallowUnknownFields()
	return decoder.Decode(req)
}

func redact(message, password string) string {
	if password != "" {
		message = strings.ReplaceAll(message, password, "[redacted]")
	}
	return message
}

func execute(ctx context.Context, req request) (response, error) {
	if req.Operation == diagnoseQuery {
		return diagnosePostgresSQL(ctx, req)
	}
	if isSQLServerEditOperation(req.Operation) {
		return executeSQLServerEdit(ctx, req), nil
	}
	if req.NativeSQLServerEdit != nil {
		return sqlServerEditIssue("invalid_request"), nil
	}
	if req.Source.Engine == "sqlserver" {
		return executeSQLServerRequest(ctx, &req)
	}
	if req.Operation == nativeQueryScriptOperation {
		return executeNativeQueryScript(ctx, req), nil
	}
	if req.SQLScript != nil {
		return queryScriptIssue("invalid_request", 0), nil
	}
	if req.Operation == nativeDataProbeOperation {
		return executeNativeDataProbe(ctx, req), nil
	}
	if req.NativeDataProbe != nil {
		return nativeDataIssueResponse("invalid_request"), nil
	}
	if req.Operation == nativeDataScanOperation {
		return executeNativeDataScan(ctx, req), nil
	}
	if req.NativeDataScan != nil {
		return nativeDataIssueResponse("invalid_request"), nil
	}
	if isNativeMigration(req.Operation) {
		return executeNativeMigration(ctx, req), nil
	}
	if req.NativeMigration != nil {
		return nativeMigrationIssueResponse("invalid_request"), nil
	}
	if err := validateWriteEnvironment(req); err != nil {
		return databasePolicyDeniedResponse(), nil
	}
	if err := enforceDatabaseWritePolicy(req); err != nil {
		return databasePolicyDeniedResponse(), nil
	}
	if isNativeSQLWrite(req.Operation) {
		return executeNativeSQLWrite(ctx, req), nil
	}
	if req.NativeSQLWrite != nil {
		return response{}, errors.New("Write review data is available only for native SQL write operations.")
	}
	if req.Operation == nativeDataTransferOperation {
		return executeNativeDataTransfer(ctx, req), nil
	}
	if req.NativeDataTransfer != nil {
		return response{}, errors.New("Transfer data is available only for native data transfer.")
	}
	if req.Operation == nativeDataOperation {
		return executeNativeDataSnapshot(ctx, req), nil
	}
	if isNativeImportOperation(req.Operation) {
		return executeNativeImport(ctx, req), nil
	}
	timeout, err := requestedQueryTimeout(req)
	if err != nil {
		return response{}, err
	}
	if timeout == 0 {
		result, err := executeRequest(ctx, req, 0)
		if errors.Is(err, errDatabasePolicyDenied) && !result.ChangeOutcomeUnknown {
			return databasePolicyDeniedResponse(), nil
		}
		return result, err
	}
	budget, cancel := context.WithTimeoutCause(ctx, timeout, errQueryPreviewTimeLimit)
	defer cancel()
	result, err := executeRequest(budget, req, timeout)
	if queryPreviewTimedOut(ctx, budget, err) {
		return response{}, queryPreviewTimeLimitError(req)
	}
	return result, err
}

func executeRequest(ctx context.Context, req request, queryTimeout time.Duration) (response, error) {
	if req.NativeImport != nil {
		return response{}, errors.New("Import data is available only for native imports.")
	}
	if err := validateNativeSchemaRequest(req); err != nil {
		return response{}, err
	}
	if err := validateMySQLNativeReview(req); err != nil {
		return response{}, err
	}
	if err := applyRemoteBrowse(&req); err != nil {
		return response{}, err
	}
	if req.SQLCursor != nil && req.Operation != "query" || req.SQLSpan != nil && req.SQLCursor == nil {
		return response{}, errors.New("SQL cursor and span are available only for a query at the cursor.")
	}
	if req.QueryRowLimit != nil {
		if req.Operation != "query" {
			return response{}, errors.New("The query preview row limit is available only when running a query.")
		}
		switch *req.QueryRowLimit {
		case 50, queryLimit, 500, maxQueryPreviewRows:
		default:
			return response{}, errors.New("Choose a query preview limit of 50, 200, 500, or 1000 rows.")
		}
	}
	switch req.Operation {
	case "sqlite-quick-check", "sqlite-full-check", "sqlite-foreign-key-check":
		result, err := checkSQLiteFile(ctx, req)
		return response{Grid: result}, err
	case "backup-sqlite-verified":
		if req.Source.Engine != "sqlite" {
			return response{}, errors.New("Verified online backup requires a workspace SQLite file.")
		}
	case "lookup-object":
		if !req.nativeInvocation || !req.Source.ReadOnly || (req.Source.Engine != "mysql" && req.Source.Engine != "postgres") {
			return response{}, errors.New("Object lookup requires a read-only native connection.")
		}
	case nativePostgresSessionActivity:
		if !req.nativeInvocation || req.Source.Engine != "postgres" || !req.Source.ReadOnly {
			return response{}, errors.New("PostgreSQL session monitoring requires a read-only PostgreSQL connection.")
		}
	case "session-activity":
		if req.Source.Engine != "postgres" && req.Source.Engine != "mysql" {
			return response{}, errors.New("Session activity requires a PostgreSQL or MySQL connection.")
		}
	case "relation-structure":
		if req.Source.Engine != "postgres" && req.Source.Engine != "mysql" {
			return response{}, errors.New("Relation structure requires a PostgreSQL or MySQL connection.")
		}
	case "index-definition":
		if req.Source.Engine == "mysql" {
			return response{}, errors.New("For MySQL, open the table definition to see its index declarations.")
		}
	}
	if req.Operation == "export-sql-file" {
		transfer, err := exportSQLFile(ctx, req)
		return response{Transfer: transfer}, err
	}
	if req.Operation == "export-query-bundle" {
		transfer, err := exportQueryBundle(ctx, req)
		return response{Transfer: transfer}, err
	}
	if req.Operation == "export-query-preview-csv" {
		transfer, err := exportQueryPreviewCSV(ctx, req)
		return response{Transfer: transfer}, err
	}
	if req.Operation == "export-connection-template" {
		transfer, err := exportConnectionTemplate(ctx, req)
		return response{Transfer: transfer}, err
	}
	if req.Operation == "verify-profile" {
		if req.Source.Engine != "postgres" && req.Source.Engine != "mysql" {
			return response{}, errors.New("Connection profile verification requires a PostgreSQL or MySQL server.")
		}
		if _, err := connectionDiagnostics(ctx, req.Source); err != nil {
			return response{}, err
		}
		return response{ProfileVerified: true}, nil
	}
	if req.Operation == "connection-diagnostics" {
		checks, err := connectionDiagnostics(ctx, req.Source)
		return response{Grid: checks}, err
	}
	db, err := connectWithOptions(req.Source, req.Operation, nil, queryTimeout)
	if err != nil {
		return response{}, err
	}
	defer db.Close()

	switch req.Operation {
	case "backup-sqlite", "backup-sqlite-verified":
		result, err := backupSQLite(ctx, db, req.Source.Engine, req.Transfer.Path, req.Operation == "backup-sqlite-verified")
		return response{Backup: result}, err
	case "native-schema-names":
		names, err := nativeSchemaNames(ctx, db, req.Source.Engine)
		if err != nil {
			return response{}, err
		}
		return response{SchemaNames: &names}, nil
	case "native-schema-snapshot":
		result, err := readNativeSchemaSnapshot(ctx, db, req.Source.Engine, *req.SchemaName)
		return response{Snapshot: result}, err
	case "schema-snapshot":
		result, err := readSchemaSnapshot(ctx, db, req.Source.Engine)
		return response{Snapshot: result}, err
	case "object-relationships":
		result, err := readObjectRelationships(ctx, db, req.Source.Engine, req.Object)
		return response{Snapshot: result}, err
	case "compare-columns":
		result, err := readCompareColumns(ctx, db, req.Source.Engine, req.Object)
		return response{Snapshot: result}, err
	case "sql-catalog":
		catalog, err := readSQLCatalog(ctx, db, req.Source.Engine, req.Object)
		return response{SQLCatalog: catalog}, err
	case "relation-structure":
		read := readRelationStructure
		if req.Source.Engine == "mysql" {
			read = readMySQLRelationStructure
		}
		result, err := read(ctx, db, req.Object)
		return response{Structure: result}, err
	case "validate-sqlite-migration":
		result, err := validateSQLiteMigration(ctx, db, req.Source.Engine, req.Migration)
		if err != nil {
			return response{}, err
		}
		return response{Grid: result, MigrationValidated: len(req.Migration)}, nil
	case "export-csv", "export-matching-csv", "export-visible-csv", "export-jsonl", "export-matching-jsonl", "export-visible-jsonl":
		result, err := exportObject(ctx, db, req)
		return response{Transfer: result}, err
	case "preview-import-csv", "import-csv", "preview-import-jsonl", "import-jsonl":
		result, err := runImport(ctx, db, req)
		var commitError *changeCommitError
		return response{Transfer: result, ChangeOutcomeUnknown: errors.As(err, &commitError)}, err
	case "objects":
		objects, more, err := listObjects(ctx, db, req.Source.Engine)
		return response{Objects: objects, MoreObjects: more}, err
	case "lookup-object":
		objects, err := lookupObject(ctx, db, req.Source.Engine, req.Object)
		return response{Objects: objects}, err
	case "search-objects":
		objects, more, err := searchObjects(ctx, db, req.Source.Engine, req.ObjectSearch)
		return response{Objects: objects, MoreObjects: more}, err
	case "data", "open-object":
		rows, err := browse(ctx, db, req)
		return response{Grid: rows}, err
	case "build-select-draft":
		draft, err := buildSelectDraft(ctx, db, req)
		return response{SelectDraft: draft}, err
	case "count-rows":
		count, err := countRows(ctx, db, req)
		return response{RowCount: count}, err
	case "session-activity", nativePostgresSessionActivity:
		result, err := readSessionActivity(ctx, db, req.Source, req.Operation)
		return response{Grid: result}, err
	case "storage-usage":
		result, err := readStorageUsage(ctx, db, req.Source.Engine)
		return response{Grid: result}, err
	case "inspect-row":
		row, err := inspectRow(ctx, db, req)
		return response{RowInspection: row}, err
	case "export-field":
		item, err := exportField(ctx, db, req)
		return response{FieldExport: item}, err
	case "columns":
		rows, err := columns(ctx, db, req.Source.Engine, req.Object)
		return response{Grid: rows}, err
	case "indexes", "index-definition":
		return readObjectIndexes(ctx, db, req)
	case "triggers", "trigger-definition":
		return readObjectTriggers(ctx, db, req)
	case "constraints":
		result, err := readObjectConstraints(ctx, db, req)
		return response{Grid: result}, err
	case "definition":
		definition, err := definition(ctx, db, req.Source.Engine, req.Object)
		return response{Definition: definition}, err
	case "query", "explain", "export-query-csv", "export-query-jsonl":
		return runQueryRequest(ctx, db, req)
	case "check-row-edits":
		return checkMySQLNativeReview(ctx, db, req.Object)
	case "plan":
		plan, err := previewChanges(ctx, db, req)
		return response{Updates: plan.updates, ChangeDigest: plan.digest}, err
	case "apply":
		err := applyChanges(ctx, db, req)
		var commitError *changeCommitError
		return response{ChangeOutcomeUnknown: errors.As(err, &commitError)}, err
	default:
		return response{}, errors.New("Unknown database operation.")
	}
}

func validateReadSQLSize(statement string) error {
	if strings.TrimSpace(statement) == "" || len(statement) > 128*1024 {
		return errors.New("Enter a SQL statement of up to 128 KiB.")
	}
	return nil
}

type preparer interface {
	PrepareContext(context.Context, string) (*sql.Stmt, error)
}

type queryer interface {
	QueryContext(context.Context, string, ...any) (*sql.Rows, error)
}

func readGrid(ctx context.Context, db queryer, limit int, statement string, args ...any) (*grid, error) {
	return readEngineGrid(ctx, db, "", limit, statement, args...)
}

func readEngineGrid(ctx context.Context, db queryer, engine string, limit int, statement string, args ...any) (*grid, error) {
	rows, err := db.QueryContext(ctx, statement, args...)
	if err != nil {
		return nil, err
	}
	return collectGridWithBudget(rows, engine, limit, 0)
}

func collectGridWithBudget(rows *sql.Rows, engine string, limit, byteLimit int) (*grid, error) {
	defer rows.Close()
	names, err := rows.Columns()
	if err != nil {
		return nil, err
	}
	if len(names) == 0 {
		return nil, errors.New("This statement did not return any columns.")
	}
	types, err := rows.ColumnTypes()
	if err != nil {
		return nil, err
	}
	visible := min(len(names), columnLimit)
	result := &grid{Columns: names[:visible], Rows: make([][]value, 0, limit), HiddenColumns: len(names) - visible}
	remaining := byteLimit
	if byteLimit > 0 {
		header, err := json.Marshal(result)
		if err != nil {
			return nil, err
		}
		if len(header) > remaining {
			return nil, errors.New("The query preview column names exceed the output size limit.")
		}
		remaining -= len(header)
	}
	raw := make([]any, len(names))
	destinations := make([]any, len(names))
	for index := range raw {
		destinations[index] = &raw[index]
	}
	for rows.Next() {
		if len(result.Rows) == limit {
			result.MoreRows = true
			break
		}
		if err := rows.Scan(destinations...); err != nil {
			return nil, err
		}
		cells := make([]value, visible)
		for index := range cells {
			cells[index] = formatGridValue(raw[index], types[index].DatabaseTypeName(), engine)
		}
		if byteLimit > 0 {
			row, err := json.Marshal(cells)
			if err != nil {
				return nil, err
			}
			cost := len(row)
			if len(result.Rows) != 0 {
				cost++ // separator between encoded rows
			}
			if cost > remaining {
				result.MoreRows = true
				break
			}
			remaining -= cost
		}
		result.Rows = append(result.Rows, cells)
	}
	// Closing a clipped stream can surface a server error from unread rows.
	closeErr := rows.Close()
	if err := rows.Err(); err != nil {
		return nil, err
	}
	if closeErr != nil {
		return nil, closeErr
	}
	return result, nil
}

func formatGridValue(raw any, dbType, engine string) value {
	if engine == "sqlite" {
		// SQLite stores BLOBs independently of column declarations, and
		// expressions may have no declared type at all.
		switch data := raw.(type) {
		case []byte:
			return binaryPreview(data)
		case string:
			preview := boundedText(data)
			if preview.Kind == "text" && !utf8.ValidString(data) {
				preview.Kind = "truncated"
				preview.Text += "…"
			}
			return preview
		}
	}
	return formatValue(raw, dbType)
}

func binaryPreview(data []byte) value {
	preview := hex.EncodeToString(data[:min(len(data), 64)])
	if len(data) > 64 {
		preview += "…"
	}
	return value{Kind: "blob", Text: preview}
}

func formatValue(raw any, dbType string) value {
	switch data := raw.(type) {
	case nil:
		return value{Kind: "null"}
	case []byte:
		switch strings.ToUpper(dbType) {
		case "BYTEA", "BINARY", "VARBINARY", "BLOB", "MEDIUMBLOB", "LONGBLOB", "TINYBLOB", "BIT":
			return binaryPreview(data)
		}
		return boundedText(string(data))
	case string:
		return boundedText(data)
	case time.Time:
		return value{Kind: "text", Text: data.Format(time.RFC3339Nano)}
	case bool:
		return value{Kind: "text", Text: strconv.FormatBool(data)}
	case float64:
		return value{Kind: "text", Text: formatFloat(data, 64)}
	case float32:
		return value{Kind: "text", Text: formatFloat(float64(data), 32)}
	default:
		return value{Kind: "text", Text: fmt.Sprint(data)}
	}
}

// formatFloat prints the shortest digits that read back as the same value, in
// plain notation where PostgreSQL also uses it (1e-4 <= |v| < 1e15) and with
// an exponent outside it, so 1234567.5 is not shown as 1.2345675e+06.
func formatFloat(number float64, bits int) string {
	switch {
	case math.IsNaN(number):
		return "NaN"
	case math.IsInf(number, 1):
		return "Infinity"
	case math.IsInf(number, -1):
		return "-Infinity"
	}
	if magnitude := math.Abs(number); magnitude == 0 || magnitude >= 1e-4 && magnitude < 1e15 {
		return strconv.FormatFloat(number, 'f', -1, bits)
	}
	return strconv.FormatFloat(number, 'e', -1, bits)
}

const previewTextBytes = 192

func boundedText(text string) value {
	if len(text) > previewTextBytes || strings.ContainsRune(text, 0) {
		end := min(len(text), previewTextBytes)
		// Cut before a character that straddles the limit instead of through it.
		for back := 0; back < utf8.UTFMax-1 && end < len(text) && end > 0 && !utf8.RuneStart(text[end]); back++ {
			end--
		}
		return value{Kind: "truncated", Text: strings.ToValidUTF8(text[:end], "�") + "…"}
	}
	return value{Kind: "text", Text: strings.ToValidUTF8(text, "�")}
}
