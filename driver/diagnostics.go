package main

import (
	"context"
	"crypto/tls"
	"database/sql"
	"errors"
	"fmt"
	"net"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"sync/atomic"
	"time"
	"unicode"
	"unicode/utf8"
)

type diagnosticTLS struct {
	version uint16
	cipher  uint16
}

func connectionDiagnostics(ctx context.Context, config source) (*grid, error) {
	start := time.Now()
	var handshake atomic.Pointer[diagnosticTLS]
	var clientPresented atomic.Bool
	db, err := connectWithOptions(config, "connection-diagnostics", &tlsObserver{
		verified: func(state tls.ConnectionState) {
			// A verified server handshake precedes the client certificate
			// callback. Reset evidence in case a prior dial attempt failed.
			clientPresented.Store(false)
			handshake.Store(&diagnosticTLS{version: state.Version, cipher: state.CipherSuite})
		},
		clientCertSent: func() { clientPresented.Store(true) },
	}, 0)
	if err != nil {
		return nil, err
	}
	defer db.Close()
	conn, err := db.Conn(ctx)
	if err != nil {
		return nil, err
	}
	defer conn.Close()
	if err := conn.PingContext(ctx); err != nil {
		return nil, err
	}
	if config.hasClientTLSIdentity() && !clientPresented.Load() {
		return nil, errors.New("The server did not request the configured TLS client certificate.")
	}
	elapsed := time.Since(start)

	report := &grid{Columns: []string{"Check", "Result"}, Rows: make([][]value, 0, 12)}
	if config.Engine == "sqlite" {
		err = sqliteConnectionChecks(ctx, conn, config, report)
	} else {
		err = serverConnectionChecks(ctx, conn, config, handshake.Load(), report)
	}
	if err != nil {
		return nil, err
	}
	addDiagnostic(report, "Connect and ping", fmt.Sprintf("%d ms", elapsed.Milliseconds()))
	return report, nil
}

func serverConnectionChecks(ctx context.Context, conn *sql.Conn, config source, negotiated *diagnosticTLS, report *grid) error {
	if negotiated == nil && !config.LocalPlaintext {
		return errors.New("The connection did not report a verified TLS handshake.")
	}
	tx, err := conn.BeginTx(ctx, &sql.TxOptions{ReadOnly: true})
	if err != nil {
		return err
	}
	defer tx.Rollback()
	var version, database, user, readOnly string
	engine := "MySQL"
	if config.Engine == "postgres" {
		engine = "PostgreSQL"
		query := "SELECT current_setting('server_version'), current_database(), current_user, current_setting('transaction_read_only')"
		if err := tx.QueryRowContext(ctx, query).Scan(&version, &database, &user, &readOnly); err != nil {
			return err
		}
		if readOnly != "on" {
			return errors.New("PostgreSQL did not verify the read-only transaction.")
		}
		readOnly = "Verified"
	} else {
		if err := tx.QueryRowContext(ctx, "SELECT VERSION(), DATABASE(), CURRENT_USER()").Scan(&version, &database, &user); err != nil {
			return err
		}
		readOnly, err = mysqlReadOnlyDiagnostic(ctx, tx)
		if err != nil {
			return err
		}
	}
	if err := tx.Rollback(); err != nil {
		return err
	}

	addDiagnostic(report, "Engine", engine)
	addDiagnostic(report, "Endpoint", redact(net.JoinHostPort(config.Host, strconv.Itoa(int(config.Port))), config.Password))
	addDiagnostic(report, "Database", redact(database, config.Password))
	addDiagnostic(report, "User", redact(user, config.Password))
	addDiagnostic(report, "Server version", redact(version, config.Password))
	if negotiated != nil {
		addDiagnostic(report, "Transport", "TLS (verified)")
		if config.SSHBastion != "" {
			addDiagnostic(report, "SSH bastion", "Verified")
		}
		addDiagnostic(report, "TLS version", tls.VersionName(negotiated.version))
		addDiagnostic(report, "TLS cipher", tls.CipherSuiteName(negotiated.cipher))
		if config.hasClientTLSIdentity() {
			addDiagnostic(report, "TLS client certificate", "Presented")
		}
	} else {
		addDiagnostic(report, "Transport", "Plaintext (numeric loopback)")
	}
	addDiagnostic(report, "Read-only transaction", readOnly)
	return nil
}

func mysqlReadOnlyDiagnostic(ctx context.Context, tx *sql.Tx) (string, error) {
	// @@transaction_read_only describes the session default, not this
	// transaction. Inspect the active transaction when instrumentation is visible.
	var access string
	err := tx.QueryRowContext(ctx, `SELECT event.ACCESS_MODE FROM performance_schema.events_transactions_current AS event
		JOIN performance_schema.threads AS thread ON thread.THREAD_ID=event.THREAD_ID
		WHERE thread.PROCESSLIST_ID=CONNECTION_ID() AND event.STATE='ACTIVE'`).Scan(&access)
	if err != nil {
		if ctx.Err() != nil {
			return "", ctx.Err()
		}
		// START TRANSACTION READ ONLY already succeeded. Restricted roles and
		// uninstrumented servers can still run the read-only probe.
		return "Accepted by server", nil
	}
	if access != "READ ONLY" {
		return "", errors.New("MySQL did not verify the read-only transaction.")
	}
	return "Verified", nil
}

func sqliteConnectionChecks(ctx context.Context, conn *sql.Conn, config source, report *grid) error {
	// The native connection opens the file in mode=ro. query_only gives this
	// probe a separately inspectable, connection-local read-only setting.
	if _, err := conn.ExecContext(ctx, "PRAGMA query_only=ON"); err != nil {
		return err
	}
	tx, err := conn.BeginTx(ctx, &sql.TxOptions{ReadOnly: true})
	if err != nil {
		return err
	}
	defer tx.Rollback()
	var version, journal string
	var readOnly, pageSize int
	if err := tx.QueryRowContext(ctx, "SELECT sqlite_version()").Scan(&version); err != nil {
		return err
	}
	if err := tx.QueryRowContext(ctx, "PRAGMA query_only").Scan(&readOnly); err != nil {
		return err
	}
	if readOnly != 1 {
		return errors.New("SQLite did not verify the read-only connection setting.")
	}
	if err := tx.QueryRowContext(ctx, "PRAGMA journal_mode").Scan(&journal); err != nil {
		return err
	}
	if err := tx.QueryRowContext(ctx, "PRAGMA page_size").Scan(&pageSize); err != nil {
		return err
	}
	if err := tx.Rollback(); err != nil {
		return err
	}
	displayPath, err := diagnosticSQLitePath(config.Path)
	if err != nil {
		return err
	}
	addDiagnostic(report, "Engine", "SQLite")
	addDiagnostic(report, "Endpoint", redact(displayPath, config.Password))
	addDiagnostic(report, "Database", redact(filepath.Base(displayPath), config.Password))
	addDiagnostic(report, "Server version", version)
	addDiagnostic(report, "Transport", "Local SQLite file")
	addDiagnostic(report, "Journal mode", strings.ToUpper(journal))
	addDiagnostic(report, "Page size", fmt.Sprintf("%d bytes", pageSize))
	addDiagnostic(report, "Read-only transaction", "Verified (read-only connection)")
	return nil
}

func diagnosticSQLitePath(path string) (string, error) {
	cwd, err := os.Getwd()
	if err != nil {
		return "", err
	}
	root, err := filepath.EvalSymlinks(cwd)
	if err != nil {
		return "", err
	}
	real, err := filepath.EvalSymlinks(path)
	if err != nil {
		return "", err
	}
	relative, err := filepath.Rel(root, real)
	if err != nil || !filepath.IsLocal(relative) {
		return "", errors.New("The SQLite file must be inside its workspace folder.")
	}
	return filepath.ToSlash(relative), nil
}

func addDiagnostic(report *grid, label, text string) {
	text = strings.TrimSpace(strings.Map(func(r rune) rune {
		if unicode.IsControl(r) || unicode.In(r, unicode.Cf, unicode.Zl, unicode.Zp) {
			return ' '
		}
		return r
	}, text))
	const limit = 192
	if len(text) > limit {
		end := limit - len("…")
		for !utf8.RuneStart(text[end]) {
			end--
		}
		text = text[:end] + "…"
	}
	report.Rows = append(report.Rows, []value{{Kind: "text", Text: label}, {Kind: "text", Text: text}})
}
