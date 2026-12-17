package main

import (
	"context"
	"errors"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

const allowDevelopment = `{"version":1,"allowed_write_environments":["development"]}`
const allowStaging = `{"version":1,"allowed_write_environments":["staging"]}`
const allowNeither = `{"version":1,"allowed_write_environments":[]}`

func TestStrictDatabasePolicy(t *testing.T) {
	for _, test := range []struct {
		data string
		bits uint8
	}{
		{allowDevelopment, writeDevelopment},
		{allowStaging, writeStaging},
		{allowNeither, 0},
		{`{"allowed_write_environments":["staging","development"],"version":1}`, writeDevelopment | writeStaging},
	} {
		if policy, err := decodeDatabasePolicy([]byte(test.data)); err != nil || !policy.managed || policy.writes != test.bits {
			t.Fatalf("policy %q returned bits %d, %v", test.data, policy.writes, err)
		}
	}
	for _, data := range []string{
		"", "null", "[]", `{"version":1}`, `{"allowed_write_environments":[]}`,
		`{"version":1,"allowed_write_environments":null}`,
		`{"version":1,"allowed_write_environments":[null]}`,
		`{"version":1,"allowed_write_environments":["development","development"]}`,
		`{"version":1,"allowed_write_environments":["production"]}`,
		`{"version":1,"allowed_write_environments":["Development"]}`,
		`{"version":1,"allowed_write_environments":[],"other": true}`,
		`{"version":1,"allowed_write_environments":[],"allowed_write_environments":["staging"]}`,
		`{"version":1,"version":1,"allowed_write_environments":[]}`,
		`{"Version":1,"allowed_write_environments":[]}`,
		`{"version":2,"allowed_write_environments":[]}`,
		allowNeither + `{}`, allowNeither + string([]byte{0xff}),
		strings.Repeat(" ", databasePolicyLimit) + allowNeither,
	} {
		if _, err := decodeDatabasePolicy([]byte(data)); !errors.Is(err, errDatabasePolicyDenied) {
			t.Fatalf("strict decoder accepted %q", data[:min(len(data), 128)])
		}
	}
}

func TestDatabasePolicyIntersectionAndFiles(t *testing.T) {
	directory := t.TempDir()
	system := filepath.Join(directory, "system-policy.json")
	extra := filepath.Join(directory, "supplemental-policy.json")
	prove := func(supplemental *string, managed bool, bits uint8, blocked bool) {
		t.Helper()
		policy, err := loadDatabasePolicy(system, supplemental)
		if blocked {
			if !errors.Is(err, errDatabasePolicyDenied) {
				t.Fatalf("expected strict policy failure, got %+v, %v", policy, err)
			}
			return
		}
		if err != nil || policy.managed != managed || policy.writes != bits {
			t.Fatalf("got policy %+v, %v; want managed=%v, bits=%v", policy, err, managed, bits)
		}
	}

	prove(nil, false, 0, false)
	prove(&extra, false, 0, true)
	relative := "relative.json"
	prove(&relative, false, 0, true)
	putDatabasePolicy(t, extra, allowDevelopment)
	prove(&extra, true, writeDevelopment, false)
	putDatabasePolicy(t, system, allowStaging)
	prove(nil, true, writeStaging, false)
	prove(&extra, true, 0, false)
	putDatabasePolicy(t, extra, `{"version":1,"allowed_write_environments":["development","staging"]}`)
	prove(&extra, true, writeStaging, false)
	putDatabasePolicy(t, system, "broken")
	prove(&extra, false, 0, true)
	if err := os.Remove(system); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink(extra, system); err == nil {
		prove(nil, false, 0, true)
	}
	prove(&directory, false, 0, true)
}

func TestSQLServerRowWritesRequireExactMachineClassification(t *testing.T) {
	const classified = `{"version":2,"allowed_write_environments":["staging","development"],"endpoints":[{"engine":"sqlserver","host":"DB.Example","port":1433,"database":"Fixture","environment":"staging"}]}`
	decode := func(document string) databasePolicy {
		t.Helper()
		policy, err := decodeDatabasePolicy([]byte(document))
		if err != nil {
			t.Fatal(err)
		}
		return policy
	}
	assert := func(policy databasePolicy, extra *string, endpoint source, environment string, allowed bool) {
		t.Helper()
		err := authorizeSQLServerRowWrite(policy, extra, endpoint, environment)
		if allowed && err != nil || !allowed && !errors.Is(err, errDatabasePolicyDenied) {
			t.Fatalf("authorization = %v, want allowed=%t", err, allowed)
		}
	}
	machine := decode(classified)
	endpoint := source{Engine: "sqlserver", Host: "db.example", Port: 1433, Database: "Fixture"}
	assert(machine, nil, endpoint, "staging", true)
	for _, environment := range []string{"", "development", "production"} {
		assert(machine, nil, endpoint, environment, false)
	}
	for _, changed := range []source{
		{Engine: "postgres", Host: "db.example", Port: 1433, Database: "Fixture"},
		{Engine: "sqlserver", Host: "db.example", Port: 1434, Database: "Fixture"},
		{Engine: "sqlserver", Host: "db.example", Port: 1433, Database: "fixture"},
		{Engine: "sqlserver", Host: "db.example", Port: 1433, Database: "Fixture", SSHBastion: "test"},
	} {
		assert(machine, nil, changed, "staging", false)
	}
	extra := filepath.Join(t.TempDir(), "supplemental.json")
	putDatabasePolicy(t, extra, classified)
	assert(databasePolicy{}, &extra, endpoint, "staging", false)
	assert(decode(allowStaging), &extra, endpoint, "staging", false)
	assert(machine, &extra, endpoint, "staging", true)
	putDatabasePolicy(t, extra, strings.ReplaceAll(classified, `"environment":"staging"`, `"environment":"development"`))
	assert(machine, &extra, endpoint, "staging", false)
	putDatabasePolicy(t, extra, allowDevelopment)
	assert(machine, &extra, endpoint, "staging", false)
	putDatabasePolicy(t, extra, "invalid")
	assert(machine, &extra, endpoint, "staging", false)

	for _, invalid := range []string{
		strings.ReplaceAll(classified, `"environment":"staging"`, `"ssh_bastion":"test","environment":"staging"`),
		strings.ReplaceAll(classified, `"database":"Fixture"`, `"database":"`+strings.Repeat("𐐀", 65)+`"`),
	} {
		if _, err := decodeDatabasePolicy([]byte(invalid)); !errors.Is(err, errDatabasePolicyDenied) {
			t.Fatal("an invalid SQL Server endpoint rule was accepted")
		}
	}
}

func TestSupplementalPolicyRejectsReplacedPathAfterOpening(t *testing.T) {
	directory := t.TempDir()
	path := filepath.Join(directory, "supplemental-policy.json")
	replacement := filepath.Join(directory, "replacement.json")
	putDatabasePolicy(t, path, allowDevelopment)
	putDatabasePolicy(t, replacement, allowNeither+strings.Repeat(" ", len(allowDevelopment)-len(allowNeither)))
	mtime := time.Unix(1600000000, 0)
	for _, name := range []string{path, replacement} {
		if err := os.Chtimes(name, mtime, mtime); err != nil {
			t.Fatal(err)
		}
	}
	file, err := openDatabasePolicyFile(path)
	if err != nil {
		t.Fatal(err)
	}
	defer file.Close()
	opened, err := file.Stat()
	if err != nil {
		t.Fatal(err)
	}
	// The open handle still contains the formerly allowed policy after the
	// administrator publishes a replacement with equal size and mtime.
	if err := os.Rename(path, filepath.Join(directory, "previous.json")); err != nil {
		t.Fatal(err)
	}
	if err := os.Rename(replacement, path); err != nil {
		t.Fatal(err)
	}
	current, err := openDatabasePolicyFile(path)
	if err != nil {
		t.Fatal(err)
	}
	defer current.Close()
	reached, err := current.Stat()
	if err != nil || os.SameFile(opened, reached) || opened.Size() != reached.Size() || !opened.ModTime().Equal(reached.ModTime()) {
		t.Fatalf("expected a distinct replacement with matching metadata: %v", err)
	}
	if _, err := readOpenedDatabasePolicy(path, file, opened); !errors.Is(err, errDatabasePolicyDenied) {
		t.Fatalf("stale open policy returned %v", err)
	}
	policy, err := readDatabasePolicyFile(path, false)
	if err != nil || !policy.managed || policy.writes != 0 {
		t.Fatalf("fresh policy got %+v, %v; want a managed denial", policy, err)
	}
}

func putDatabasePolicy(t *testing.T, path, text string) {
	t.Helper()
	if err := os.WriteFile(path, []byte(text), 0o600); err != nil {
		t.Fatal(err)
	}
}

func TestDatabasePolicyDispatchDeniesAllServerMutations(t *testing.T) {
	path := filepath.Join(t.TempDir(), "database-policy.json")
	putDatabasePolicy(t, path, allowNeither)
	t.Setenv("DATAFLECT_DATABASE_POLICY", path)
	digest := strings.Repeat("a", 64)
	development := "development"
	for _, test := range []request{
		{Operation: "apply", Source: source{Engine: "postgres"}},
		{Operation: "apply", Source: source{Engine: "postgres"}, WriteEnvironment: &development, ReviewedChangeDigest: digest},
		{Operation: "apply", Source: source{Engine: "mysql"}, NativeReview: &development, ReviewedChangeDigest: digest},
		{Operation: "import-csv", Source: source{Engine: "postgres"}},
		{Operation: "import-jsonl", Source: source{Engine: "mysql"}},
		{Operation: nativeImportApply, Source: source{Engine: "postgres"}, NativeImport: &nativeImportInput{Environment: development}},
		{Operation: nativeSQLWriteApply, Source: source{Engine: "mysql"}, NativeSQLWrite: &nativeSQLWriteRequest{Environment: development, Digest: digest}},
		{Operation: nativeDataTransferOperation, Source: source{Engine: "postgres"}, NativeDataTransfer: &nativeDataTransferRequest{Environment: development}},
	} {
		result, err := execute(context.Background(), test)
		if err != nil || !result.PolicyDenied || result.Error != errDatabasePolicyDenied.Error() || result.ChangeOutcomeUnknown {
			t.Fatalf("%s got %+v, %v; want a known policy denial before any DB connection", test.Operation, result, err)
		}
	}
	putDatabasePolicy(t, path, "invalid")
	for _, operation := range []string{"query", "objects", "verify-profile", "plan", nativeImportPreview, nativeSQLWriteReview, nativeDataOperation} {
		if err := enforceDatabaseWritePolicy(request{Source: source{Engine: "postgres"}, Operation: operation}); err != nil {
			t.Fatalf("read-only operation %s was denied: %v", operation, err)
		}
	}
	if err := enforceDatabaseWritePolicy(request{Source: source{Engine: "sqlite"}, Operation: "apply"}); err != nil {
		t.Fatalf("server policy affected SQLite edits: %v", err)
	}
	putDatabasePolicy(t, path, allowDevelopment)
	for _, engine := range []string{"postgres", "mysql"} {
		for _, operation := range []string{"apply", "import-csv", "import-jsonl"} {
			if err := enforceDatabaseWritePolicy(request{Source: source{Engine: engine}, Operation: operation}); !errors.Is(err, errDatabasePolicyDenied) {
				t.Fatalf("legacy %s was allowed by a managed file without an environment", operation)
			}
		}
	}
}

func TestNativePostgresWriteEnvironmentBindsReviewedDigest(t *testing.T) {
	development, staging := "development", "staging"
	req := request{Operation: "plan", Source: source{Engine: "postgres"}, WriteEnvironment: &development}
	if err := validateWriteEnvironment(req); err != nil {
		t.Fatal(err)
	}
	before, err := digestChanges(req, "", nil, nil)
	if err != nil {
		t.Fatal(err)
	}
	req.WriteEnvironment = &staging
	after, err := digestChanges(req, "", nil, nil)
	if err != nil || before == after {
		t.Fatalf("changing environment did not invalidate PostgreSQL review: %v", err)
	}
	req.Operation = "apply"
	if err := validateWriteEnvironment(req); !errors.Is(err, errDatabasePolicyDenied) {
		t.Fatal("apply accepted without a reviewed digest")
	}
	req.ReviewedChangeDigest = after
	if err := validateWriteEnvironment(req); err != nil {
		t.Fatal(err)
	}
	req.Operation = "import-csv"
	if err := validateWriteEnvironment(req); !errors.Is(err, errDatabasePolicyDenied) {
		t.Fatal("legacy import accepted a self-asserted environment")
	}
}

func TestLiveDatabaseWritePolicy(t *testing.T) {
	for _, fixture := range []struct{ engine, port, password string }{
		{"postgres", "DATAFLECT_DB_TEST_CATALOG_POSTGRES_PORT", "DATAFLECT_DB_TEST_POSTGRES_PASSWORD"},
		{"mysql", "DATAFLECT_DB_TEST_CATALOG_MYSQL_PORT", "DATAFLECT_DB_TEST_MYSQL_PASSWORD"},
	} {
		t.Run(fixture.engine, func(t *testing.T) {
			config := catalogFixture(t, fixture.engine, fixture.port, fixture.password)
			db := catalogConnection(t, config)
			item := object{Schema: config.Database, Name: "dataflect_managed_policy_test", Kind: "table"}
			options := " ENGINE=InnoDB"
			if fixture.engine == "postgres" {
				item.Schema, options = "public", ""
			}
			table := qualified(fixture.engine, item)
			catalogExec(t, db, "CREATE TABLE "+table+" (id INTEGER PRIMARY KEY, note VARCHAR(30))"+options)
			t.Cleanup(func() { catalogExec(t, db, "DROP TABLE "+table) })
			catalogExec(t, db, "INSERT INTO "+table+" VALUES (1,'before')")
			path := filepath.Join(t.TempDir(), "policy.json")
			putDatabasePolicy(t, path, allowDevelopment)
			t.Setenv("DATAFLECT_DATABASE_POLICY", path)
			read := config
			read.ReadOnly = true
			statement := "UPDATE " + table + " SET note='after' WHERE id=1"
			reviewRequest := request{Operation: nativeSQLWriteReview, Source: read, SQL: statement, NativeSQLWrite: &nativeSQLWriteRequest{Environment: "development"}}
			review, err := execute(context.Background(), reviewRequest)
			if err != nil || review.NativeSQLWrite == nil || review.NativeSQLWriteIssue != nil {
				t.Fatalf("could not acquire read-only review: %+v, %v", review.NativeSQLWriteIssue, err)
			}
			apply := request{Operation: nativeSQLWriteApply, Source: config, SQL: statement,
				NativeSQLWrite: &nativeSQLWriteRequest{Environment: "development", Digest: review.NativeSQLWrite.Digest}}
			expectNote := func(want string) {
				t.Helper()
				result, err := execute(context.Background(), request{Operation: "query", Source: read, SQL: "SELECT note FROM " + table})
				if err != nil || result.Grid == nil || len(result.Grid.Rows) != 1 || result.Grid.Rows[0][0].Text != want {
					t.Fatalf("read under managed policy did not return %q: %v", want, err)
				}
			}
			for _, denied := range []string{allowStaging, "malformed"} {
				putDatabasePolicy(t, path, denied)
				blocked, err := execute(context.Background(), apply)
				if err != nil || !blocked.PolicyDenied || blocked.ChangeOutcomeUnknown || blocked.NativeSQLWrite != nil {
					t.Fatalf("revoked review was not cleanly denied: %+v, %v", blocked, err)
				}
				expectNote("before")
			}
			putDatabasePolicy(t, path, allowDevelopment)
			if fixture.engine == "postgres" {
				// Observe apply after its dispatch gate and while its target
				// lock is pending, then revoke before it can issue DML.
				ctx, cancel := context.WithTimeout(context.Background(), 4*time.Second)
				defer cancel()
				guard, err := db.BeginTx(ctx, nil)
				if err != nil {
					t.Fatal(err)
				}
				defer guard.Rollback()
				if _, err := guard.ExecContext(ctx, "LOCK TABLE "+table+" IN SHARE ROW EXCLUSIVE MODE"); err != nil {
					t.Fatal(err)
				}
				type result struct {
					response response
					error    error
				}
				finished := make(chan result, 1)
				go func() {
					reply, err := execute(ctx, apply)
					finished <- result{reply, err}
				}()
				for {
					var waiting bool
					err := db.QueryRowContext(ctx, `SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_locks WHERE relation=$1::regclass
						AND mode='ShareRowExclusiveLock' AND NOT granted)`, table).Scan(&waiting)
					if err != nil {
						t.Fatal("no server evidence of a pending apply lock")
					}
					if waiting {
						break
					}
					time.Sleep(10 * time.Millisecond)
				}
				putDatabasePolicy(t, path, allowStaging)
				if err := guard.Rollback(); err != nil {
					t.Fatal(err)
				}
				revoked := <-finished
				if revoked.error != nil || !revoked.response.PolicyDenied || revoked.response.ChangeOutcomeUnknown {
					t.Fatalf("in-flight policy revocation was not a clean rejection: %+v", revoked)
				}
				expectNote("before")
				putDatabasePolicy(t, path, allowDevelopment)
			}
			result, err := execute(context.Background(), apply)
			if err != nil || result.PolicyDenied || result.NativeSQLWrite == nil || result.NativeSQLWrite.Rows == nil || *result.NativeSQLWrite.Rows != 1 {
				t.Fatalf("restored development policy did not allow the approved review: %+v, %v", result, err)
			}
			expectNote("after")
		})
	}
}
