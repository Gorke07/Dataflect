package main

import (
	"context"
	"database/sql"
	"encoding/binary"
	"encoding/json"
	"errors"
	"io"
	"os/signal"
	"strconv"
	"syscall"
	"time"
)

const (
	nativeExportCSV          = "native-export-csv"
	nativeExportJSONL        = "native-export-jsonl"
	nativeExportMagic        = "CYDBEXP1"
	nativeExportChunkMax     = 64 * 1024
	nativeExportRequestLimit = 512 * 1024
)

type nativeExportRequest struct {
	Operation  string                    `json:"operation"`
	Source     source                    `json:"source"`
	Object     *object                   `json:"object,omitempty"`
	Browse     *remoteBrowse             `json:"browse,omitempty"`
	SQL        *string                   `json:"sql,omitempty"`
	Parameters map[string]queryParameter `json:"parameters,omitempty"`
}

func isNativeExportOperation(operation string) bool {
	return operation == nativeExportCSV || operation == nativeExportJSONL
}

func decodeNativeExportRequest(input io.Reader, operation string, native bool) (request, error) {
	bounded, err := strictFileExportRequest(input, nativeExportRequestLimit)
	if err != nil {
		return request{}, err
	}
	data, err := io.ReadAll(bounded)
	if err != nil {
		return request{}, err
	}
	var incoming nativeExportRequest
	if err := decodeUniqueJSONObject(data, func(key string, decoder *json.Decoder) error {
		decoder.DisallowUnknownFields()
		switch key {
		case "operation":
			return decoder.Decode(&incoming.Operation)
		case "source":
			return decodeRestoreSource(decoder, &incoming.Source)
		case "object":
			return decoder.Decode(&incoming.Object)
		case "browse":
			return decoder.Decode(&incoming.Browse)
		case "sql":
			return decoder.Decode(&incoming.SQL)
		case "parameters":
			var raw json.RawMessage
			if err := decoder.Decode(&raw); err != nil {
				return err
			}
			parameters, err := decodeNativeQueryParameters(raw)
			incoming.Parameters = parameters
			return err
		default:
			return errors.New("Unexpected native export request field.")
		}
	}); err != nil {
		return request{}, err
	}
	if incoming.Source.Engine == "sqlserver" {
		return decodeSQLServerExportRequest(incoming, operation, native)
	}
	if !isNativeExportOperation(operation) || incoming.Operation != operation || !incoming.Source.ReadOnly ||
		(incoming.Source.Engine != "postgres" && incoming.Source.Engine != "mysql") || incoming.Source.Path != "" ||
		(incoming.SQL == nil) == (incoming.Object == nil) {
		return request{}, errors.New("Invalid native export request.")
	}
	req := request{Source: incoming.Source, Operation: operation}
	if incoming.SQL != nil {
		if incoming.Browse != nil {
			return request{}, errors.New("SQL exports do not accept relation browsing settings.")
		}
		req.SQL, req.Parameters = *incoming.SQL, incoming.Parameters
		return req, validateReadSQLSize(req.SQL)
	}
	if incoming.Parameters != nil {
		return request{}, errors.New("Relation exports do not accept SQL parameters.")
	}
	req.Object = *incoming.Object
	if !validBrowseColumnName(req.Object.Schema) || !validBrowseColumnName(req.Object.Name) {
		return request{}, errors.New("Choose an exact catalog relation.")
	}
	switch req.Object.Kind {
	case "table", "view":
	case "materialized view", "foreign table":
		if req.Source.Engine != "postgres" {
			return request{}, errors.New("Choose a MySQL table or view.")
		}
	default:
		return request{}, errors.New("Choose a server relation to export.")
	}
	if incoming.Browse != nil {
		if incoming.Browse.Page != 0 {
			return request{}, errors.New("Native exports read the matching rows from the first page onward.")
		}
		// Interpret controls exactly like the table preview, then omit paging.
		browse := request{Operation: "open-object", Source: req.Source, Browse: incoming.Browse}
		if err := applyRemoteBrowse(&browse); err != nil {
			return request{}, err
		}
		req.Filters, req.Sorts, req.browseSearch = browse.Filters, browse.Sorts, browse.browseSearch
	}
	return req, nil
}

func runNativeExportCLI(parent context.Context, operation string, native bool, input io.Reader, output io.Writer) error {
	ctx, stopSignal := signal.NotifyContext(parent, syscall.SIGTERM)
	defer stopSignal()
	ctx, cancel := context.WithTimeout(ctx, operationTimeout(operation))
	defer cancel()
	if writer, ok := output.(interface{ SetWriteDeadline(time.Time) error }); ok {
		// A slow consumer must not extend the export deadline when the
		// operating system supports deadlines for this output descriptor.
		deadline, _ := ctx.Deadline()
		_ = writer.SetWriteDeadline(deadline)
	}

	req, err := decodeNativeExportRequest(input, operation, native)
	if err != nil {
		return err
	}
	if recoveryEventNegotiated(ctx) && !validSQLServerSource(req.Source) {
		return errSQLServerRequest
	}
	framed := &nativeExportFrames{ctx: ctx, output: output}
	if req.Source.Engine == "sqlserver" {
		count, err := runSQLServerNativeExport(ctx, req, framed)
		if err != nil {
			return err
		}
		return framed.finish(count)
	}
	db, err := connect(req.Source, operation)
	if err != nil {
		return err
	}
	count, streamErr := nativeExportRows(ctx, db, req, framed)
	closeErr := db.Close()
	if streamErr != nil || closeErr != nil {
		return errors.Join(streamErr, closeErr)
	}
	return framed.finish(count)
}

func nativeExportRows(ctx context.Context, db *sql.DB, req request, output io.Writer) (count int, err error) {
	tx, err := db.BeginTx(ctx, &sql.TxOptions{ReadOnly: true})
	if err != nil {
		return 0, err
	}
	defer func() {
		if rollback := tx.Rollback(); err == nil {
			err = rollback
		}
	}()
	engine, format := req.Source.Engine, formatForExport(req.Operation)
	var options exportStreamOptions
	var mode string
	if engine == "mysql" {
		var zone string
		if err := tx.QueryRowContext(ctx, "SELECT @@session.sql_mode, @@session.time_zone").Scan(&mode, &zone); err != nil {
			return 0, err
		}
		options.mysqlTime = &mysqlExportTime{zone: mysqlFixedTransferZone(zone)}
	}
	if req.SQL != "" {
		statementSQL, args, required, bindErr := bindQueryParameters(engine, mode, req.SQL, req.Parameters)
		if bindErr != nil {
			return 0, bindErr
		}
		if len(required) != 0 && req.Parameters == nil {
			return 0, errors.New("Supply all SQL parameters before exporting.")
		}
		if err := checkReadQuery(engine, statementSQL, mode, exportQuery); err != nil {
			return 0, err
		}
		statement, prepareErr := tx.PrepareContext(ctx, statementSQL)
		if prepareErr != nil {
			return 0, prepareErr
		}
		defer func() {
			if closeErr := statement.Close(); err == nil {
				err = closeErr
			}
		}()
		return streamExportRowsWithOptions(ctx, output, engine, format, options, func(ctx context.Context) (*sql.Rows, error) {
			return statement.QueryContext(ctx, args...)
		})
	}
	if err := requireVisibleCatalogObject(ctx, tx, engine, req.Object); err != nil {
		return 0, err
	}
	headers, err := inspectExportProjection(ctx, tx, engine, req.Object)
	if err != nil {
		return 0, err
	}
	if len(headers) == 0 || len(headers) > transferMaxFields {
		return 0, errors.New("Native exports require a result with 1 to 512 fields.")
	}
	query, args, err := dataQuery(ctx, tx, req, nil)
	if err != nil {
		return 0, err
	}
	query += " LIMIT " + strconv.Itoa(transferMaxRows+1)
	return streamExportRowsWithOptions(ctx, output, engine, format, options, func(ctx context.Context) (*sql.Rows, error) {
		return tx.QueryContext(ctx, query, args...)
	})
}

// A success trailer is emitted only after the caller closes the rows,
// statement, transaction and database. Partial frames are not publishable.
type nativeExportFrames struct {
	ctx     context.Context
	output  io.Writer
	started bool
	bytes   int
	backup  bool
}

func (frames *nativeExportFrames) start() error {
	if frames.started {
		return nil
	}
	magic := nativeExportMagic
	if frames.backup {
		magic = nativePostgresBackupMagic
	}
	if err := writeExportBytes(frames.output, []byte(magic)); err != nil {
		return err
	}
	frames.started = true
	return nil
}

func (frames *nativeExportFrames) Write(payload []byte) (int, error) {
	limit := transferMaxBytes
	if frames.backup {
		limit = postgresBackupArchiveLimit
	}
	if len(payload) > limit-frames.bytes {
		if frames.backup {
			return 0, errPostgresBackupTooLarge
		}
		return 0, errors.New("The native export exceeds the 128 MiB transfer limit.")
	}
	written := 0
	for written < len(payload) {
		if err := frames.ctx.Err(); err != nil {
			return written, err
		}
		if err := frames.start(); err != nil {
			return written, err
		}
		length := min(nativeExportChunkMax, len(payload)-written)
		var header [4]byte
		binary.BigEndian.PutUint32(header[:], uint32(length))
		if err := writeExportBytes(frames.output, header[:]); err != nil {
			return written, err
		}
		if err := writeExportBytes(frames.output, payload[written:written+length]); err != nil {
			return written, err
		}
		written += length
		frames.bytes += length
	}
	return written, nil
}

func (frames *nativeExportFrames) finish(count int) error {
	if frames.backup {
		if count <= 0 || count != frames.bytes {
			return errPostgresArchiveInvalid
		}
	} else if count < 0 || count > transferMaxRows {
		return errors.New("The native export exceeds the row count limit.")
	}
	if err := frames.ctx.Err(); err != nil {
		return err
	}
	if err := frames.start(); err != nil {
		return err
	}
	if err := frames.ctx.Err(); err != nil {
		return err
	}
	var trailer [8]byte
	binary.BigEndian.PutUint32(trailer[4:], uint32(count))
	return writeExportBytes(frames.output, trailer[:])
}

func writeExportBytes(output io.Writer, bytes []byte) error {
	count, err := output.Write(bytes)
	if err == nil && count != len(bytes) {
		return io.ErrShortWrite
	}
	return err
}
