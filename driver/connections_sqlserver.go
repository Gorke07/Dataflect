package main

import (
	"context"
	"crypto/tls"
	"database/sql"
	"errors"
	"fmt"
	"net"
	"strconv"
	"strings"
	"sync/atomic"
	"time"
	"unicode/utf16"

	mssql "github.com/microsoft/go-mssqldb"
	"github.com/microsoft/go-mssqldb/msdsn"
)

var errSQLServerRequest = errors.New("SQL Server supports only native read-only connections and catalog previews.")
var errSQLServerRoute = errors.New("SQL Server attempted to use a different network endpoint.")

func sqlServerReadOperation(operation string) bool {
	switch operation {
	case "verify-profile", "connection-diagnostics", "objects", "lookup-object", "search-objects", "native-schema-names", "sql-catalog", "open-object", "relation-structure", "object-relationships", "query", "explain":
		return true
	default:
		return false
	}
}

func validSQLServerSource(config source) bool {
	return config.ReadOnly && validSQLServerDirectSource(config)
}

func validSQLServerDirectSource(config source) bool {
	if config.Engine != "sqlserver" || !config.validSessionTimeZone() || config.LocalPlaintext || config.SSHBastion != "" || config.Path != "" || config.hasClientTLSIdentity() {
		return false
	}
	if config.Host == "" || config.Port == 0 || !validServerHost(config.Host) || strings.ContainsRune(config.User, '\\') {
		return false
	}
	for _, value := range []string{config.User, config.Password, config.Database} {
		if value == "" || len(value) > 512 || strings.ContainsRune(value, 0) || len(utf16.Encode([]rune(value))) > 128 {
			return false
		}
	}
	return true
}

func executeSQLServerRequest(ctx context.Context, req *request) (response, error) {
	selectPlan := req.Operation == "query" || req.Operation == "explain"
	if !req.nativeInvocation || !sqlServerReadOperation(req.Operation) || !validSQLServerSource(req.Source) ||
		!selectPlan && (req.SQL != "" || req.Parameters != nil) || req.SQLCursor != nil || req.SQLSpan != nil || req.SQLScript != nil ||
		req.QueryTimeoutSeconds != nil || req.QueryRowLimit != nil || req.WriteEnvironment != nil || req.NativeReview != nil {
		return response{}, errSQLServerRequest
	}
	var preview sqlServerSelect
	if selectPlan {
		if !validSQLServerPreviewRequest(req) {
			return response{}, errSQLServerRequest
		}
		var required []string
		var err error
		preview, required, err = prepareSQLServerSelect(req.SQL, req.Parameters)
		if err != nil {
			return response{}, err
		}
		if len(required) != 0 {
			return response{RequiredParameters: required}, nil
		}
	}
	if req.Operation == "relation-structure" && (req.Browse != nil || req.Page != 0 || req.Filters != nil || req.Sorts != nil ||
		req.SelectColumns != nil || req.SchemaName != nil || req.IndexName != nil || req.TriggerName != nil ||
		!validSQLServerIdentifier(req.Object.Schema) || !validSQLServerIdentifier(req.Object.Name) || req.Object.Kind != "table" && req.Object.Kind != "view") {
		return response{}, errSQLServerRequest
	}
	if req.Operation == "object-relationships" && !validSQLServerRelationshipsRequest(*req) {
		return response{}, errSQLServerRequest
	}
	ctx, cancel := context.WithTimeout(ctx, operationTimeout(req.Operation))
	defer cancel()
	started := time.Now()
	session, err := connectVerifiedSQLServer(ctx, req.Source)
	if err != nil {
		return response{}, err
	}
	defer session.close()
	switch req.Operation {
	case "verify-profile":
		return response{ProfileVerified: true}, nil
	case "connection-diagnostics":
		return response{Grid: sqlServerDiagnostics(req.Source, session.version, session.database, session.login, session.handshake, time.Since(started))}, nil
	case "query":
		return runSQLServerSelect(ctx, session.conn, preview)
	case "explain":
		// SHOWPLAN is scoped to the physical connection. Discard it even if
		// cancellation or a transport error prevents clearing the setting.
		session.db.SetMaxIdleConns(0)
		return runSQLServerExplain(ctx, session.conn, preview)
	default:
		return dispatchSQLServerRead(ctx, session.conn, req)
	}
}

type sqlServerSession struct {
	db                       *sql.DB
	conn                     *sql.Conn
	version, database, login string
	handshake                diagnosticTLS
}

func (s *sqlServerSession) close() error {
	return errors.Join(s.conn.Close(), s.db.Close())
}

func connectVerifiedSQLServer(ctx context.Context, config source) (*sqlServerSession, error) {
	if !validSQLServerDirectSource(config) {
		return nil, errSQLServerRequest
	}
	transport, err := tlsSettings(config)
	if err != nil {
		return nil, nativeTLSSetupError{err}
	}
	session := &sqlServerSession{}
	transport.VerifyConnection = func(state tls.ConnectionState) error {
		if len(state.VerifiedChains) == 0 {
			return nativeTLSSetupError{errors.New("SQL Server TLS certificate was not verified.")}
		}
		session.handshake = diagnosticTLS{version: state.Version, cipher: state.CipherSuite}
		return nil
	}
	var verified atomic.Bool
	db := openSQLServer(ctx, config, transport, &verified)
	conn, err := db.Conn(ctx)
	if err != nil {
		_ = db.Close()
		// The 1.x connector flattens the TDS 7 TLS handshake error with %v.
		// Match only its fixed prefix, and never expose the underlying text.
		if strings.HasPrefix(err.Error(), "TLS Handshake failed:") || err.Error() == "server does not support encryption" {
			return nil, nativeTLSSetupError{err}
		}
		return nil, err
	}
	session.db, session.conn = db, conn
	if session.handshake.version == 0 {
		_ = session.close()
		return nil, nativeTLSSetupError{errors.New("SQL Server did not report a verified TLS handshake.")}
	}
	const identity = "SELECT CONVERT(nvarchar(128),SERVERPROPERTY(N'ProductVersion')), DB_NAME(), ORIGINAL_LOGIN()"
	if err := conn.QueryRowContext(ctx, identity).Scan(&session.version, &session.database, &session.login); err != nil {
		_ = session.close()
		return nil, err
	}
	if session.database != config.Database || session.version == "" || session.login == "" {
		_ = session.close()
		return nil, errors.New("SQL Server did not verify the selected database. Use its exact catalog name.")
	}
	verified.Store(config.ReadOnly)
	return session, nil
}

func sqlServerDiagnostics(config source, version, database, login string, negotiated diagnosticTLS, elapsed time.Duration) *grid {
	report := &grid{Columns: []string{"Check", "Result"}, Rows: make([][]value, 0, 9)}
	addDiagnostic(report, "Engine", "SQL Server")
	addDiagnostic(report, "Endpoint", redact(net.JoinHostPort(config.Host, strconv.Itoa(int(config.Port))), config.Password))
	addDiagnostic(report, "Database", redact(database, config.Password))
	addDiagnostic(report, "User", redact(login, config.Password))
	addDiagnostic(report, "Server version", redact(version, config.Password))
	addDiagnostic(report, "Transport", "TLS (verified)")
	addDiagnostic(report, "TLS version", tls.VersionName(negotiated.version))
	addDiagnostic(report, "TLS cipher", tls.CipherSuiteName(negotiated.cipher))
	addDiagnostic(report, "Read-only transaction", "Not available")
	addDiagnostic(report, "Connect and verify", fmt.Sprintf("%d ms", elapsed.Milliseconds()))
	return report
}

func openSQLServer(ctx context.Context, config source, transport *tls.Config, verified *atomic.Bool) *sql.DB {
	connector := mssql.NewConnectorConfig(msdsn.Config{
		Host:                      config.Host,
		Port:                      uint64(config.Port),
		Database:                  config.Database,
		User:                      config.User,
		Password:                  config.Password,
		Encryption:                msdsn.EncryptionRequired,
		TLSConfig:                 transport,
		HostInCertificateProvided: true,
		AppName:                   connectionApplicationName,
		Workstation:               "Dataflect",
		DisableRetry:              true,
		DialTimeout:               5 * time.Second,
		Protocols:                 []string{"tcp"},
	})
	host := config.Host
	if ip := net.ParseIP(host); ip != nil {
		host = ip.String()
	}
	connector.Dialer = sqlServerEndpointDialer{request: ctx, address: net.JoinHostPort(host, strconv.Itoa(int(config.Port))), verified: verified}
	db := sql.OpenDB(connector)
	db.SetMaxOpenConns(1)
	return db
}

type sqlServerEndpointDialer struct {
	request  context.Context
	address  string
	verified *atomic.Bool
}

// Required by the driver to hand the configured DNS name through unmodified.
func (sqlServerEndpointDialer) HostName() string { return "Dataflect" }

func (d sqlServerEndpointDialer) DialContext(ctx context.Context, network, address string) (net.Conn, error) {
	if network != "tcp" || address != d.address {
		return nil, errSQLServerRoute
	}
	conn, err := (&net.Dialer{}).DialContext(ctx, network, address)
	if err != nil {
		return nil, err
	}
	// The connector may block in prelogin/TLS without reading the context.
	// A verified read can instead try TDS ATTENTION before we forcibly close
	// its socket. Bound the grace below the app's companion shutdown budget.
	stop := context.AfterFunc(d.request, func() {
		if d.verified != nil && d.verified.Load() {
			time.Sleep(sqlServerAttentionGrace)
		}
		_ = conn.Close()
	})
	return &sqlServerContextConn{Conn: conn, stop: stop}, nil
}

const sqlServerAttentionGrace = 300 * time.Millisecond

type sqlServerContextConn struct {
	net.Conn
	stop func() bool
}

func (c *sqlServerContextConn) Close() error {
	c.stop()
	return c.Conn.Close()
}
