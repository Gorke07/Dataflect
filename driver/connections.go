package main

import (
	"bytes"
	"context"
	"crypto/tls"
	"crypto/x509"
	"database/sql"
	"database/sql/driver"
	"encoding/json"
	"encoding/pem"
	"errors"
	"net"
	"net/url"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"sync/atomic"
	"time"
	"unicode"

	"github.com/go-sql-driver/mysql"
	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgconn"
	"github.com/jackc/pgx/v5/pgconn/ctxwatch"
	"github.com/jackc/pgx/v5/stdlib"
	"github.com/mattn/go-sqlite3"
)

type source struct {
	SSHBastion           string `json:"ssh_bastion,omitempty"`
	Engine               string `json:"engine"`
	Path                 string `json:"path,omitempty"`
	Host                 string `json:"host,omitempty"`
	Port                 uint16 `json:"port,omitempty"`
	Database             string `json:"database,omitempty"`
	User                 string `json:"user,omitempty"`
	Password             string `json:"password,omitempty"`
	LocalPlaintext       bool   `json:"local_plaintext,omitempty"`
	CACertificatePEM     string `json:"ca_certificate_pem,omitempty"`
	ClientCertificatePEM string `json:"client_certificate_pem,omitempty"`
	ClientPrivateKeyPEM  string `json:"client_private_key_pem,omitempty"`
	MySQLSessionTimeZone string `json:"mysql_session_time_zone,omitempty"`
	ReadOnly             bool   `json:"read_only,omitempty"`
}

var errMySQLSessionTimeZone = errors.New("A fixed MySQL or MariaDB session time zone must use an offset from -13:59 to +14:00.")

func (config *source) UnmarshalJSON(data []byte) error {
	type otherSourceFields source
	fields := struct {
		*otherSourceFields
		SessionTimeZone json.RawMessage `json:"mysql_session_time_zone"`
	}{otherSourceFields: (*otherSourceFields)(config)}
	decoder := json.NewDecoder(bytes.NewReader(data))
	decoder.DisallowUnknownFields()
	if err := decoder.Decode(&fields); err != nil {
		return err
	}
	if fields.SessionTimeZone == nil {
		return nil
	}
	if config.Engine != "mysql" || bytes.Equal(fields.SessionTimeZone, []byte("null")) ||
		json.Unmarshal(fields.SessionTimeZone, &config.MySQLSessionTimeZone) != nil || !validMySQLProfileTimeZone(config.MySQLSessionTimeZone) {
		return errMySQLSessionTimeZone
	}
	return nil
}

func (config source) validSessionTimeZone() bool {
	zone := config.MySQLSessionTimeZone
	return zone == "" || config.Engine == "mysql" && validMySQLProfileTimeZone(zone)
}

func validMySQLProfileTimeZone(zone string) bool {
	return len(zone) == 6 && (zone[0] == '+' || zone[0] == '-') && zone != "-00:00" && zone != "-14:00" && mysqlFixedTransferZone(zone) != nil
}

const connectionApplicationName = "Dataflect Database Manager"

func init() {
	sql.Register("dataflect-sqlite", &sqlite3.SQLiteDriver{ConnectHook: configureSQLite})
	sql.Register("dataflect-sqlite-read", &sqlite3.SQLiteDriver{ConnectHook: func(conn *sqlite3.SQLiteConn) error {
		if err := configureSQLite(conn); err != nil {
			return err
		}
		conn.RegisterAuthorizer(func(action int, _, second, _ string) int {
			switch action {
			case sqlite3.SQLITE_SELECT, sqlite3.SQLITE_READ, 33: // SQLITE_RECURSIVE
				return sqlite3.SQLITE_OK
			case sqlite3.SQLITE_FUNCTION:
				if !strings.EqualFold(second, "load_extension") {
					return sqlite3.SQLITE_OK
				}
			}
			return sqlite3.SQLITE_DENY
		})
		return nil
	}})
}

func configureSQLite(conn *sqlite3.SQLiteConn) error {
	_, err := conn.Exec("PRAGMA trusted_schema=OFF", nil)
	return err
}

func operationTimeout(operation string) time.Duration {
	switch operation {
	case "sql-catalog":
		return 2 * time.Second
	case "count-rows":
		return 8 * time.Second
	case "storage-usage", nativeDataOperation, nativeDataScanOperation, nativeDataProbeOperation, nativeSQLWriteReview, nativeSQLWriteApply, nativeMigrationReview, nativeMigrationApply, sqlServerEditReview, sqlServerEditApply:
		return 30 * time.Second
	case nativeDataTransferOperation, nativeImportInspect, nativeImportPreview, nativeImportApply, "native-export-csv", "native-export-jsonl", "export-csv", "export-matching-csv", "export-query-csv", "export-jsonl", "export-matching-jsonl", "export-query-jsonl", "export-field",
		"export-visible-csv", "export-visible-jsonl",
		"preview-import-csv", "import-csv", "preview-import-jsonl", "import-jsonl", "backup-sqlite", "backup-sqlite-verified",
		"sqlite-quick-check", "sqlite-full-check", "sqlite-foreign-key-check":
		return 90 * time.Second
	default:
		return 12 * time.Second
	}
}

func connect(config source, operation string) (*sql.DB, error) {
	return connectWithOptions(config, operation, nil, 0)
}

type tlsObserver struct {
	verified       func(tls.ConnectionState)
	clientCertSent func()
}

func connectWithOptions(config source, operation string, observe *tlsObserver, queryTimeout time.Duration) (*sql.DB, error) {
	if !config.validSessionTimeZone() {
		return nil, errMySQLSessionTimeZone
	}
	if config.ReadOnly && (operation == "apply" || operation == "import-csv" || operation == "import-jsonl" || operation == nativeImportApply || operation == nativeDataTransferOperation || operation == nativeSQLWriteApply) {
		return nil, errors.New("This connection is read-only.")
	}
	address := net.JoinHostPort(config.Host, strconv.Itoa(int(config.Port)))
	bastion, err := configuredSSHBastion(config, address)
	if err != nil {
		return nil, err
	}
	if config.Engine == "sqlite" {
		if config.hasClientTLSIdentity() {
			return nil, errors.New("TLS client certificates require a PostgreSQL or MySQL connection.")
		}
		return sqlite(config.Path, operation, queryTimeout)
	}
	if config.Host == "" || config.Port == 0 || config.User == "" || config.Database == "" {
		return nil, errors.New("Enter a hostname, port, user and database.")
	}
	if !validServerHost(config.Host) {
		return nil, errors.New("Enter a single hostname or IP address.")
	}
	transport, err := tlsSettings(config)
	if err != nil {
		if nativeReadOperation(operation) || operation == "connection-diagnostics" {
			return nil, nativeTLSSetupError{err}
		}
		return nil, err
	}
	if transport != nil && observe != nil {
		// Built-in certificate and hostname checks still run before this callback.
		transport.VerifyConnection = func(state tls.ConnectionState) error {
			observe.verified(state)
			return nil
		}
		if selectCertificate := transport.GetClientCertificate; selectCertificate != nil {
			transport.GetClientCertificate = func(request *tls.CertificateRequestInfo) (*tls.Certificate, error) {
				certificate, err := selectCertificate(request)
				if err == nil && len(certificate.Certificate) > 0 {
					observe.clientCertSent()
				}
				return certificate, err
			}
		}
	}
	timeout := operationTimeout(operation)
	statementTimeout := max(timeout-2*time.Second, timeout/2)
	if queryTimeout > 0 {
		timeout, statementTimeout = queryTimeout, queryTimeout
	}
	switch config.Engine {
	case "postgres":
		// Supply TLS explicitly so pgx doesn't read certificate files from the
		// user's home directory or add a plaintext fallback.
		params := url.Values{
			"sslmode": {"disable"}, "sslcertmode": {"disable"}, "sslrootcert": {""},
			"passfile": {""}, "connect_timeout": {"5"},
		}
		uri := url.URL{Scheme: "postgres", User: url.UserPassword(config.User, config.Password), Host: address, Path: "/" + config.Database, RawPath: "/" + url.PathEscape(config.Database), RawQuery: params.Encode()}
		pg, err := pgx.ParseConfig(uri.String())
		if err != nil {
			return nil, errors.New("Invalid PostgreSQL connection settings.")
		}
		// The URL parser falls back to PGPASSWORD when its password is empty.
		pg.Password = config.Password
		pg.TLSConfig = transport
		if config.hasClientTLSIdentity() {
			// Parsing with sslcertmode=disable blocks file-backed identities.
			// Require the in-memory identity on every physical connection.
			pg.SSLCertMode = "require"
		}
		pg.Fallbacks = nil
		if config.ReadOnly {
			// Deliver cancellation on a second TLS connection. The default
			// watcher closes the main socket, which can leave the server busy.
			pg.BuildContextWatcherHandler = func(conn *pgconn.PgConn) ctxwatch.Handler {
				return &pgconn.CancelRequestContextWatcherHandler{Conn: conn, DeadlineDelay: 500 * time.Millisecond}
			}
		}
		pg.RuntimeParams["statement_timeout"] = strconv.FormatInt(statementTimeout.Milliseconds(), 10)
		pg.RuntimeParams["lock_timeout"] = "5000"
		pg.RuntimeParams["standard_conforming_strings"] = "on"
		pg.RuntimeParams["application_name"] = connectionApplicationName
		if bastion != nil {
			// Let the verified OpenSSH hop resolve the DB endpoint. pgx's
			// local resolver would reject names only visible from that host.
			pg.LookupFunc = func(_ context.Context, host string) ([]string, error) { return []string{host}, nil }
			pg.DialFunc = bastion.dial
		}
		var options []stdlib.OptionOpenDB
		if config.hasClientTLSIdentity() {
			options = append(options, stdlib.OptionBeforeConnect(requirePostgresClientIdentity))
		}
		return openServerConnector(stdlib.GetConnector(*pg, options...), bastion), nil
	case "mysql":
		cfg := mysql.NewConfig()
		cfg.User, cfg.Passwd, cfg.DBName = config.User, config.Password, config.Database
		cfg.Net, cfg.Addr = "tcp", address
		cfg.ClientFoundRows = true
		cfg.ConnectionAttributes = "program_name:" + connectionApplicationName
		cfg.Timeout, cfg.ReadTimeout, cfg.WriteTimeout = 5*time.Second, timeout, timeout
		cfg.TLS = transport
		if zone := config.MySQLSessionTimeZone; zone != "" {
			// go-sql-driver applies these parameters after authentication on
			// every physical connection. Only canonical offsets reach SQL.
			cfg.Params = map[string]string{"time_zone": "'" + zone + "'"}
		}
		if isNativeExportOperation(operation) || isNativeImportOperation(operation) || operation == nativeDataOperation || operation == nativeDataScanOperation || operation == nativeDataProbeOperation || operation == nativeQueryScriptOperation || operation == nativeDataTransferOperation || isNativeSQLWrite(operation) || isNativeMigration(operation) {
			// Native transfers keep connector diagnostics out of stderr.
			cfg.Logger = &mysql.NopLogger{}
		}
		if bastion != nil {
			cfg.DialFunc = bastion.dial
			cfg.Logger = &mysql.NopLogger{}
		}
		connector, err := mysql.NewConnector(cfg)
		if err != nil {
			return nil, errors.New("Invalid MySQL connection settings.")
		}
		if config.hasClientTLSIdentity() {
			connector = mysqlClientIdentityConnector{Connector: connector, config: cfg}
		}
		return openServerConnector(connector, bastion), nil
	default:
		return nil, errors.New("Unknown database engine.")
	}
}

func validServerHost(host string) bool {
	return !strings.ContainsAny(host, ",/\\[]%") &&
		(!strings.Contains(host, ":") || net.ParseIP(host) != nil) &&
		!strings.ContainsFunc(host, func(char rune) bool { return unicode.IsSpace(char) || unicode.IsControl(char) })
}

func openServerConnector(connector driver.Connector, bastion *sshBastion) *sql.DB {
	if bastion != nil {
		connector = sshDatabaseConnector{connector}
	}
	return sql.OpenDB(connector)
}

var errMissingClientIdentityExchange = nativeTLSSetupError{errors.New("The server did not request the configured TLS client certificate.")}

func observeClientIdentityExchange(transport *tls.Config) (*tls.Config, *atomic.Bool) {
	observed := transport.Clone()
	var presented atomic.Bool
	selectCertificate := transport.GetClientCertificate
	verifyServer := transport.VerifyConnection
	// A resumed session would omit this handshake's certificate exchange.
	observed.ClientSessionCache = nil
	observed.VerifyConnection = func(state tls.ConnectionState) error {
		// pgx can try more than one resolved address. Reset on every verified
		// handshake so a certificate presented to one peer cannot count for another.
		presented.Store(false)
		if verifyServer != nil {
			return verifyServer(state)
		}
		return nil
	}
	observed.GetClientCertificate = func(request *tls.CertificateRequestInfo) (*tls.Certificate, error) {
		certificate, err := selectCertificate(request)
		if err != nil {
			return nil, nativeTLSSetupError{err}
		}
		presented.Store(certificate != nil && len(certificate.Certificate) > 0)
		return certificate, nil
	}
	return observed, &presented
}

func requirePostgresClientIdentity(_ context.Context, config *pgx.ConnConfig) error {
	transport, presented := observeClientIdentityExchange(config.TLSConfig)
	config.TLSConfig = transport
	config.AfterNetConnect = func(ctx context.Context, _ *pgconn.Config, conn net.Conn) (net.Conn, error) {
		secure, ok := conn.(*tls.Conn)
		if !ok {
			return conn, errMissingClientIdentityExchange
		}
		// pgx establishes TLS lazily. Complete the exchange before it sends
		// the PostgreSQL startup packet and password authentication begins.
		if err := secure.HandshakeContext(ctx); err != nil {
			return conn, err
		}
		if !presented.Load() {
			return conn, errMissingClientIdentityExchange
		}
		return conn, nil
	}
	return nil
}

type mysqlClientIdentityConnector struct {
	driver.Connector
	config *mysql.Config
}

func (connector mysqlClientIdentityConnector) Connect(ctx context.Context) (driver.Conn, error) {
	config := connector.config.Clone()
	transport, presented := observeClientIdentityExchange(config.TLS)
	config.TLS = transport
	physical, err := mysql.NewConnector(config)
	if err != nil {
		return nil, err
	}
	conn, err := physical.Connect(ctx)
	if err != nil {
		return nil, err
	}
	// MySQL's connector performs TLS and password authentication together.
	// Refuse to give database/sql a connection where identity was not exchanged.
	if !presented.Load() {
		_ = conn.Close()
		return nil, errMissingClientIdentityExchange
	}
	return conn, nil
}

func tlsSettings(config source) (*tls.Config, error) {
	if config.LocalPlaintext {
		if config.hasClientTLSIdentity() {
			return nil, errors.New("A TLS client certificate and private key require TLS.")
		}
		if config.CACertificatePEM != "" {
			return nil, errors.New("A custom certificate authority requires TLS.")
		}
		address := net.ParseIP(config.Host)
		if address == nil || !address.IsLoopback() {
			return nil, errors.New("Plaintext connections require a numeric loopback address.")
		}
		return nil, nil
	}
	transport := &tls.Config{ServerName: config.Host, MinVersion: tls.VersionTLS12}
	if config.hasClientTLSIdentity() {
		certificate, err := tlsClientCertificate(config.ClientCertificatePEM, config.ClientPrivateKeyPEM)
		if err != nil {
			return nil, err
		}
		transport.GetClientCertificate = func(request *tls.CertificateRequestInfo) (*tls.Certificate, error) {
			if err := request.SupportsCertificate(certificate); err != nil {
				return nil, errors.New("The server did not accept the configured TLS client certificate's issuer or signature algorithm.")
			}
			return certificate, nil
		}
	}
	if config.CACertificatePEM == "" {
		return transport, nil
	}
	const maxPEM = 32 * 1024
	if len(config.CACertificatePEM) > maxPEM {
		return nil, errors.New("The certificate authority bundle must be at most 32 KiB.")
	}
	pool := x509.NewCertPool()
	for input := bytes.TrimSpace([]byte(config.CACertificatePEM)); len(input) > 0; {
		if !bytes.HasPrefix(input, []byte("-----BEGIN CERTIFICATE-----")) {
			return nil, errors.New("Enter a PEM bundle containing only CA certificates.")
		}
		block, rest := pem.Decode(input)
		if block == nil || block.Type != "CERTIFICATE" || len(block.Headers) != 0 {
			return nil, errors.New("Enter a PEM bundle containing only CA certificates.")
		}
		certificate, err := x509.ParseCertificate(block.Bytes)
		if err != nil || !certificate.IsCA {
			return nil, errors.New("The bundle contains an invalid or non-CA certificate.")
		}
		pool.AddCert(certificate)
		input = bytes.TrimSpace(rest)
	}
	if strings.TrimSpace(config.CACertificatePEM) == "" {
		return nil, errors.New("Enter a PEM bundle containing at least one CA certificate.")
	}
	transport.RootCAs = pool
	return transport, nil
}

func (config source) hasClientTLSIdentity() bool {
	return config.ClientCertificatePEM != "" || config.ClientPrivateKeyPEM != ""
}

func tlsClientCertificate(chainPEM, privateKeyPEM string) (*tls.Certificate, error) {
	if chainPEM == "" || privateKeyPEM == "" {
		return nil, errors.New("Provide the TLS client certificate and its private key together.")
	}
	if len(chainPEM) > 32*1024 {
		return nil, errors.New("The TLS client certificate chain must be at most 32 KiB.")
	}
	if len(privateKeyPEM) > 16*1024 {
		return nil, errors.New("The TLS client private key must be at most 16 KiB.")
	}
	var chain []*x509.Certificate
	for input := bytes.TrimSpace([]byte(chainPEM)); len(input) > 0; {
		block, rest := decodeClientPEM(input, "CERTIFICATE")
		if block == nil {
			return nil, errors.New("Enter a PEM chain containing only TLS client certificates.")
		}
		certificate, err := x509.ParseCertificate(block.Bytes)
		if err != nil {
			return nil, errors.New("The TLS client certificate chain contains an invalid certificate.")
		}
		chain = append(chain, certificate)
		input = rest
	}
	if len(chain) == 0 {
		return nil, errors.New("Enter a PEM chain containing a TLS client certificate.")
	}
	leaf := chain[0]
	if !tlsClientAuthAllowed(leaf) || leaf.KeyUsage != 0 && leaf.KeyUsage&x509.KeyUsageDigitalSignature == 0 {
		return nil, errors.New("The selected certificate cannot authenticate a TLS client.")
	}
	now := time.Now()
	for i, certificate := range chain {
		if now.Before(certificate.NotBefore) || now.After(certificate.NotAfter) {
			return nil, errors.New("The TLS client certificate chain contains a certificate outside its validity period.")
		}
		if i > 0 {
			child := chain[i-1]
			if !bytes.Equal(child.RawIssuer, certificate.RawSubject) || child.CheckSignatureFrom(certificate) != nil ||
				bytes.Equal(child.Raw, certificate.Raw) || !tlsClientAuthAllowed(certificate) {
				return nil, errors.New("Order the TLS client certificate chain from the client certificate to its issuer certificates.")
			}
		}
	}
	var key *pem.Block
	for _, kind := range []string{"PRIVATE KEY", "RSA PRIVATE KEY", "EC PRIVATE KEY"} {
		if block, rest := decodeClientPEM(bytes.TrimSpace([]byte(privateKeyPEM)), kind); block != nil && len(rest) == 0 {
			key = block
			break
		}
	}
	if key == nil {
		return nil, errors.New("Enter one unencrypted PEM TLS client private key.")
	}
	pair, err := tls.X509KeyPair(pem.EncodeToMemory(&pem.Block{Type: "CERTIFICATE", Bytes: leaf.Raw}), pem.EncodeToMemory(key))
	if err != nil {
		return nil, errors.New("The TLS client private key is invalid or does not match the certificate.")
	}
	pair.Leaf = leaf
	for _, certificate := range chain[1:] {
		pair.Certificate = append(pair.Certificate, certificate.Raw)
	}
	return &pair, nil
}

func tlsClientAuthAllowed(certificate *x509.Certificate) bool {
	if len(certificate.ExtKeyUsage) == 0 && len(certificate.UnknownExtKeyUsage) == 0 {
		return true
	}
	for _, usage := range certificate.ExtKeyUsage {
		if usage == x509.ExtKeyUsageClientAuth || usage == x509.ExtKeyUsageAny {
			return true
		}
	}
	return false
}

func decodeClientPEM(input []byte, kind string) (*pem.Block, []byte) {
	begin := []byte("-----BEGIN " + kind + "-----")
	end := []byte("-----END " + kind + "-----")
	if !bytes.HasPrefix(input, begin) {
		return nil, nil
	}
	footer := bytes.Index(input, end)
	if footer < 0 {
		return nil, nil
	}
	// Limit pem.Decode to this block so malformed input cannot be skipped
	// in favor of a later valid block.
	boundary := footer + len(end)
	encoded := input[:boundary]
	block, leftover := pem.Decode(encoded)
	if block == nil || block.Type != kind || len(block.Headers) != 0 || len(leftover) != 0 ||
		bytes.Contains(encoded[len(begin):], []byte("-----BEGIN ")) {
		return nil, nil
	}
	trailing := input[boundary:]
	rest := bytes.TrimSpace(trailing)
	if len(rest) > 0 {
		leading := bytes.TrimLeft(trailing, " \t\r\n")
		if !bytes.ContainsRune(trailing[:len(trailing)-len(leading)], '\n') {
			return nil, nil
		}
	}
	return block, rest
}

func sqlite(path, operation string, queryTimeout time.Duration) (*sql.DB, error) {
	if !filepath.IsAbs(path) {
		return nil, errors.New("Choose a workspace SQLite file.")
	}
	real, err := filepath.EvalSymlinks(path)
	if err != nil {
		return nil, err
	}
	cwd, err := os.Getwd()
	if err != nil {
		return nil, err
	}
	root, err := filepath.EvalSymlinks(cwd)
	if err != nil {
		return nil, err
	}
	relative, err := filepath.Rel(root, real)
	if err != nil || relative == ".." || strings.HasPrefix(relative, ".."+string(filepath.Separator)) {
		return nil, errors.New("The SQLite file must be inside its workspace folder.")
	}
	ext := filepath.Ext(real)
	if ext != ".db" && ext != ".sqlite" && ext != ".sqlite3" {
		return nil, errors.New("Choose a .db, .sqlite or .sqlite3 workspace file.")
	}
	info, err := os.Stat(real)
	if err != nil {
		return nil, err
	}
	if !info.Mode().IsRegular() {
		return nil, errors.New("Choose a regular SQLite database file.")
	}

	driver, mode := "dataflect-sqlite", "ro"
	switch operation {
	case "query", "explain", "export-query-csv", "export-query-jsonl":
		driver = "dataflect-sqlite-read"
	case "apply", "import-csv", "import-jsonl":
		mode = "rw"
	}
	busyTimeout := 5 * time.Second
	if queryTimeout > 0 {
		busyTimeout = min(busyTimeout, queryTimeout)
	}
	params := url.Values{"mode": {mode}, "_busy_timeout": {strconv.FormatInt(busyTimeout.Milliseconds(), 10)}, "_foreign_keys": {"on"}}
	return sql.Open(driver, sqliteFileURI(real, params.Encode()))
}

func sqliteFileURI(path, query string) string {
	filename := filepath.ToSlash(path)
	if volume := filepath.VolumeName(path); len(volume) == 2 && volume[1] == ':' {
		filename = "/" + filename
	}
	uri := url.URL{Scheme: "file", Path: filename, RawQuery: query}
	return uri.String()
}
