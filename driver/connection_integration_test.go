package main

import (
	"context"
	"crypto/rand"
	"crypto/tls"
	"crypto/x509"
	"errors"
	"os"
	"slices"
	"strings"
	"testing"
	"time"
)

func TestMySQLDriver(t *testing.T) {
	config := tlsFixture(t, "mysql", "DATAFLECT_DB_TEST_MYSQL_PORT")
	ctx, cancel := context.WithTimeout(context.Background(), 20*time.Second)
	defer cancel()
	db, err := connect(config, "objects")
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()

	name := "orders_" + strings.ToLower(rand.Text())
	table := quote(config.Engine, name)
	if _, err := db.ExecContext(ctx, `CREATE TABLE `+table+` (
		tenant_id int NOT NULL, order_id int NOT NULL, amount decimal(10,2) NOT NULL,
		note varchar(100) NULL, PRIMARY KEY (tenant_id, order_id)) ENGINE=InnoDB`); err != nil {
		t.Fatal(err)
	}
	defer func() {
		if _, err := db.Exec(`DROP TABLE ` + table); err != nil {
			t.Error(err)
		}
	}()
	if _, err := db.ExecContext(ctx, `INSERT INTO `+table+` VALUES (1,1,42.00,'Priority'),(1,2,55.00,NULL)`); err != nil {
		t.Fatal(err)
	}

	base := request{Source: config, Operation: "objects"}
	objects := assertExecute(t, base).Objects
	index := slices.IndexFunc(objects, func(item object) bool { return item.Name == name })
	if index < 0 {
		t.Fatalf("unexpected objects: %+v", objects)
	}
	base.Object = objects[index]
	base.Operation = "columns"
	fields := assertExecute(t, base).Grid.Rows
	if len(fields) != 4 || fields[0][4].Text != "1" || fields[1][4].Text != "2" {
		t.Fatalf("unexpected column metadata: %+v", fields)
	}
	base.Operation = "definition"
	if got := assertExecute(t, base).Definition; !strings.Contains(got, "PRIMARY KEY (`tenant_id`,`order_id`)") {
		t.Fatalf("definition did not include the composite key: %s", got)
	}
	base.Operation = "data"
	base.Filters = []filter{{Column: "note", Term: "PRIOR"}}
	filtered := assertExecute(t, base).Grid.Rows
	if len(filtered) != 1 || filtered[0][3].Text != "Priority" {
		t.Fatalf("unexpected filtered rows: %+v", filtered)
	}
	base.Operation = "query"
	base.SQL = "SELECT amount, note FROM " + table + " ORDER BY order_id"
	rows := assertExecute(t, base).Grid.Rows
	if len(rows) != 2 || rows[0][0].Text != "42.00" || rows[1][1].Kind != "null" {
		t.Fatalf("unexpected query result: %+v", rows)
	}

	base.Operation = "apply"
	base.Changes = []change{{
		Column: "amount",
		Original: map[string]value{
			"tenant_id": {Kind: "text", Text: "1"},
			"order_id":  {Kind: "text", Text: "1"},
			"amount":    {Kind: "text", Text: "42.00"},
		},
		Replacement: value{Kind: "text", Text: "43.25"},
	}}
	assertExecute(t, base)
	if _, err := execute(ctx, base); err == nil || !strings.Contains(err.Error(), "rolled back") {
		t.Fatalf("expected stale edit to fail, got %v", err)
	}
	base.Operation = "query"
	found := assertExecute(t, base).Grid.Rows
	if found[0][0].Text != "43.25" || found[1][0].Text != "55.00" {
		t.Fatalf("unexpected rows after edit: %+v", found)
	}
}

func TestServerTLSVerification(t *testing.T) {
	for _, fixture := range []struct {
		engine string
		port   string
	}{
		{"mysql", "DATAFLECT_DB_TEST_MYSQL_PORT"},
		{"postgres", "DATAFLECT_DB_TEST_POSTGRES_PORT"},
	} {
		t.Run(fixture.engine, func(t *testing.T) {
			config := tlsFixture(t, fixture.engine, fixture.port)
			if err := pingFixture(config); err != nil {
				t.Fatal(err)
			}
			systemRoots := config
			systemRoots.CACertificatePEM = ""
			var verification *tls.CertificateVerificationError
			if err := pingFixture(systemRoots); !errors.As(err, &verification) {
				t.Fatalf("expected untrusted private CA, got %v", err)
			}
			wrongHost := config
			wrongHost.Host = "localhost"
			var wrongName x509.HostnameError
			if err := pingFixture(wrongHost); !errors.As(err, &wrongName) {
				t.Fatalf("expected certificate name mismatch, got %v", err)
			}
		})
	}
}

func tlsFixture(t *testing.T, engine, portVariable string) source {
	t.Helper()
	port := os.Getenv(portVariable)
	caFile := os.Getenv("DATAFLECT_DB_TEST_CA_PATH")
	if port == "" || caFile == "" {
		t.Skip("requires an isolated database fixture with loopback TLS")
	}
	certificate, err := os.ReadFile(caFile)
	if err != nil {
		t.Fatal(err)
	}
	config := source{
		Engine: engine, Host: "127.0.0.1", Port: parseTestPort(t, port),
		User: "db_test", Database: "postgres", CACertificatePEM: string(certificate),
		Password: os.Getenv("DATAFLECT_DB_TEST_POSTGRES_PASSWORD"),
	}
	if engine == "mysql" {
		config.Database = "dataflect_db_test"
		config.Password = os.Getenv("DATAFLECT_DB_TEST_MYSQL_PASSWORD")
	}
	return config
}

func pingFixture(config source) error {
	ctx, cancel := context.WithTimeout(context.Background(), 8*time.Second)
	defer cancel()
	db, err := connect(config, "objects")
	if err != nil {
		return err
	}
	defer db.Close()
	return db.PingContext(ctx)
}
