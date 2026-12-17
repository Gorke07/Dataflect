package main

import (
	"context"
	"crypto/tls"
	"crypto/x509"
	"database/sql/driver"
	"errors"
	"io"
	"net"
	"strings"

	"github.com/go-sql-driver/mysql"
	"github.com/jackc/pgx/v5/pgconn"
)

type nativeReadIssue struct {
	Code string `json:"code"`
}

// Keep the existing diagnostic text for legacy callers, while letting the
// native caller report a fixed error without certificate or connection data.
type nativeTLSSetupError struct{ error }

func nativeReadOperation(operation string) bool {
	switch operation {
	case "verify-profile", "query", "explain", "objects", "lookup-object", "search-objects", "open-object", "sql-catalog", "session-activity", nativePostgresSessionActivity, nativeQueryScriptOperation, diagnoseQuery:
		return true
	default:
		return false
	}
}

func nativeReadRequest(req request) bool {
	if req.Source.Engine == "sqlserver" {
		return req.nativeInvocation && req.Source.ReadOnly && sqlServerReadOperation(req.Operation)
	}
	return req.nativeInvocation && req.Source.ReadOnly &&
		(req.Source.Engine == "postgres" || req.Source.Engine == "mysql") && nativeReadOperation(req.Operation)
}

func nativeReadIssueCode(ctx context.Context, err error) string {
	switch {
	case errors.Is(ctx.Err(), context.Canceled) || errors.Is(err, context.Canceled):
		return "cancelled"
	case errors.Is(ctx.Err(), context.DeadlineExceeded) || errors.Is(err, context.DeadlineExceeded) ||
		errors.Is(err, errQueryPreviewTimeLimit) || postgresStatementTimedOut(err) ||
		mysqlStatementTimedOut("mysql", err) || mysqlStatementTimedOut("mariadb", err):
		return "timeout"
	case errors.Is(err, errSQLServerUnsupportedSelect):
		return "syntax_error"
	}

	var postgres *pgconn.PgError
	if errors.As(err, &postgres) {
		switch postgres.Code {
		case "28P01": // invalid password
			return "authentication_failed"
		case "28000", "42501": // connection authorization / insufficient privilege
			return "permission_denied"
		case "42601":
			return "syntax_error"
		case "3D000", "57P03": // invalid database / server cannot accept connections
			return "connection_failed"
		}
		if strings.HasPrefix(postgres.Code, "08") {
			return "connection_failed"
		}
		return "failed"
	}

	var mysqlError *mysql.MySQLError
	if errors.As(err, &mysqlError) {
		switch mysqlError.Number {
		case 1045, 1698: // access rejected during authorization
			return "authentication_failed"
		case 1044, 1142, 1143, 1227, 1370: // database, table, column, administrative or routine privilege
			return "permission_denied"
		case 1064, 1149:
			return "syntax_error"
		case 3159: // insecure transport prohibited
			return "tls_failed"
		case 1042, 1043, 1049, 1053:
			return "connection_failed"
		default:
			return "failed"
		}
	}

	var ssh *sshIssue
	if errors.As(err, &ssh) {
		if ssh.Code == "tls_required" {
			return "tls_failed"
		}
		return "connection_failed"
	}
	var sqlServer interface{ SQLErrorNumber() int32 }
	if errors.As(err, &sqlServer) {
		switch sqlServer.SQLErrorNumber() {
		case 18452, 18456:
			return "authentication_failed"
		case 229, 230, 262, 916:
			return "permission_denied"
		case 4060:
			return "connection_failed"
		case 1222:
			return "timeout"
		}
		return "failed"
	}
	var setup nativeTLSSetupError
	var verification *tls.CertificateVerificationError
	var header tls.RecordHeaderError
	var alert tls.AlertError
	var unknownAuthority x509.UnknownAuthorityError
	var hostname x509.HostnameError
	var certificate x509.CertificateInvalidError
	if errors.Is(err, mysql.ErrNoTLS) || errors.As(err, &setup) || errors.As(err, &verification) ||
		errors.As(err, &header) || errors.As(err, &alert) || errors.As(err, &unknownAuthority) ||
		errors.As(err, &hostname) || errors.As(err, &certificate) {
		return "tls_failed"
	}

	var pgConnect *pgconn.ConnectError
	var netOp *net.OpError
	var dns *net.DNSError
	if errors.Is(err, driver.ErrBadConn) || errors.Is(err, mysql.ErrInvalidConn) || errors.Is(err, errSQLServerRoute) ||
		errors.Is(err, io.EOF) || errors.Is(err, io.ErrUnexpectedEOF) ||
		errors.As(err, &pgConnect) || errors.As(err, &netOp) || errors.As(err, &dns) {
		return "connection_failed"
	}
	return "failed"
}
