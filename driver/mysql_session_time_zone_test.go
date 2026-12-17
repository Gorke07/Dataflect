package main

import (
	"database/sql"
	"encoding/json"
	"os"
	"strings"
	"testing"
)

func TestMySQLSessionTimeZoneWire(t *testing.T) {
	for _, test := range []struct {
		engine string
		value  string
		valid  bool
	}{
		{"mysql", `""`, false},
		{"mysql", `"+00:00"`, true},
		{"mysql", `"-00:01"`, true},
		{"mysql", `"-13:59"`, true},
		{"mysql", `"+14:00"`, true},
		{"mysql", `"-00:00"`, false},
		{"mysql", `"-14:00"`, false},
		{"mysql", `"+14:01"`, false},
		{"mysql", `"+01:60"`, false},
		{"mysql", `"+1:00"`, false},
		{"mysql", `"+01:00 "`, false},
		{"mysql", `"UTC"`, false},
		{"mysql", `"+00:00'"`, false},
		{"mysql", `null`, false},
		{"mysql", `0`, false},
		{"postgres", `"+00:00"`, false},
		{"sqlite", `"+00:00"`, false},
		{"sqlserver", `"+00:00"`, false},
	} {
		t.Run(test.engine+"/"+test.value, func(t *testing.T) {
			payload := `{"mysql_session_time_zone":` + test.value + `,"engine":"` + test.engine + `"}`
			var ordinary, strict source
			err := json.Unmarshal([]byte(payload), &ordinary)
			strictErr := decodeRestoreSource(json.NewDecoder(strings.NewReader(payload)), &strict)
			if (err == nil) != test.valid || (strictErr == nil) != test.valid || test.valid && ordinary != strict {
				t.Fatalf("expected valid=%t, ordinary=%v, strict=%v", test.valid, err, strictErr)
			}
		})
	}
	for _, engine := range []string{"mysql", "postgres", "sqlite", "sqlserver"} {
		payload := `{"engine":"` + engine + `"}`
		query := `{"operation":"query","source":` + payload + `,"sql":"SELECT 1"}`
		var req request
		if err := decodeRequest(strings.NewReader(query), "query", &req); err != nil || req.Source.MySQLSessionTimeZone != "" {
			t.Fatalf("omitting the session time zone no longer preserves %s defaults: %v", engine, err)
		}
		var strict source
		if err := decodeRestoreSource(json.NewDecoder(strings.NewReader(payload)), &strict); err != nil || strict.MySQLSessionTimeZone != "" {
			t.Fatalf("omitting the session time zone no longer preserves %s restore defaults: %v", engine, err)
		}
	}
}

func TestLiveMySQLSessionTimeZone(t *testing.T) {
	const fixture = "DATAFLECT_TEST_NATIVE_MYSQL_RECOVERY_"
	address := os.Getenv(fixture + "SOURCE")
	if address == "" {
		t.Skip("requires the disposable MySQL or MariaDB recovery fixture")
	}
	port, ok := strings.CutPrefix(address, "recovery_reader@127.0.0.1:")
	port, matchedDatabase := strings.CutSuffix(port, " recoverysource")
	if !ok || !matchedDatabase {
		t.Fatal("expected the disposable MySQL-family recovery fixture")
	}
	ca, err := os.ReadFile(os.Getenv(fixture + "CA"))
	if err != nil {
		t.Fatal(err)
	}
	config := source{Engine: "mysql", Host: "127.0.0.1", Port: parseTestPort(t, port), Database: "recoverysource",
		User: "recovery_reader", Password: os.Getenv(fixture + "SOURCE_PASSWORD"), CACertificatePEM: string(ca), ReadOnly: true}
	ctx := t.Context()
	for _, zone := range []string{"", "+05:45", "-03:30", ""} {
		config.MySQLSessionTimeZone = zone
		db := catalogConnection(t, config)
		first, err := db.Conn(ctx)
		if err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() { first.Close() })
		check := func(row *sql.Row) {
			t.Helper()
			var global, session string
			want := zone
			if want == "" {
				want = "SYSTEM"
			}
			if err := row.Scan(&global, &session); err != nil || global != "SYSTEM" || session != want {
				t.Fatalf("global=%q session=%q, want global SYSTEM and session %q: %v", global, session, want, err)
			}
		}
		const query = "SELECT @@global.time_zone, @@session.time_zone"
		check(first.QueryRowContext(ctx, query))
		// Holding the first session forces this pooled request to open another.
		check(db.QueryRowContext(ctx, query))
	}
}
