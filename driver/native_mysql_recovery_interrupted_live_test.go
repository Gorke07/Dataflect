package main

import (
	"bytes"
	"context"
	"encoding/binary"
	"encoding/json"
	"os"
	"path/filepath"
	"slices"
	"testing"
	"time"
)

func TestLiveMySQLRecoveryLosesAcknowledgementAfterDataCommit(t *testing.T) {
	original := mysqlRecoveryFixture(t, "SOURCE")
	maintenance := mysqlRecoveryFixture(t, "MAINTENANCE")
	const destination = "recoveryui"
	if os.Getenv(mysqlRecoveryFixturePrefix+"NEW_UI_DATABASE") != destination {
		t.Fatal("use the disposable MySQL recovery fixture")
	}
	ctx, stop := context.WithTimeout(context.Background(), 30*time.Second)
	defer stop()
	admin := mysqlRecoveryAdmin(t)
	occupied := func() bool {
		return recoveryQuery[bool](t, ctx, admin, "SELECT EXISTS(SELECT 1 FROM information_schema.SCHEMATA WHERE BINARY SCHEMA_NAME=?)", destination)
	}
	if occupied() {
		t.Fatal("interrupted recovery requires a fresh destination")
	}
	before := mysqlRecoverySnapshot(t, ctx, admin, original.Database)
	var archive bytes.Buffer
	if _, err := writeMySQLBackupWithTools(ctx, original, &archive, mysqlRecoveryToolResolver(t)); err != nil {
		t.Fatal(err)
	}
	policy := filepath.Join(t.TempDir(), "policy.json")
	if err := os.WriteFile(policy, []byte(`{"version":1,"allowed_write_environments":["development"]}`), 0o600); err != nil {
		t.Fatal(err)
	}
	t.Setenv("DATAFLECT_DATABASE_POLICY", policy)
	fixtureRoot := filepath.Dir(os.Getenv(mysqlRecoveryFixturePrefix + "CA"))
	relay := startMySQLReplyLossRelay(t, maintenance, fixtureRoot, func(query string) bool { return query == "COMMIT" })
	maintenance.Port = relay.port

	send := func(operation string, review *postgresRestoreReview) nativePostgresRestoreReply {
		t.Helper()
		metadata, err := json.Marshal(struct {
			Operation   string                 `json:"operation"`
			Source      source                 `json:"source"`
			Destination string                 `json:"destination"`
			Environment string                 `json:"environment"`
			Review      *postgresRestoreReview `json:"review,omitempty"`
		}{operation, maintenance, destination, "development", review})
		if err != nil {
			t.Fatal(err)
		}
		var input bytes.Buffer
		if err := binary.Write(&input, binary.BigEndian, uint32(len(metadata))); err != nil {
			t.Fatal(err)
		}
		input.Write(metadata)
		input.Write(archive.Bytes())
		return getNativeServerRestoreReply(ctx, &input, "mysql")
	}
	review := send("native-mysql-restore-review", nil)
	if review.Review == nil || review.Issue != nil || occupied() {
		t.Fatalf("expected a fresh read-only review, got %+v", review.Issue)
	}
	maintenance.ReadOnly = false
	started := time.Now()
	applied := send("native-mysql-restore-apply", review.Review)
	if applied.Issue == nil || applied.Issue.Outcome != postgresRestoreUnknown || applied.Issue.Code != "failed" || applied.Result != nil {
		t.Fatalf("lost data commit acknowledgement must report unknown: %+v", applied.Issue)
	}
	if relay.requests.Load() != 1 || relay.acknowledged.Load() != 1 {
		t.Fatalf("expected one live COMMIT and one withheld OK, sent=%d acknowledged=%d", relay.requests.Load(), relay.acknowledged.Load())
	}
	if !occupied() {
		t.Fatal("the independently queried target must exist after the withheld data commit acknowledgement")
	}
	after := mysqlRecoverySnapshot(t, ctx, admin, destination)
	if !slices.Equal(before[2:], after[2:]) {
		t.Fatal("independently queried restored rows or columns differ from the source")
	}
	if recoveryQuery[int](t, ctx, admin, "SELECT count(*) FROM information_schema.REFERENTIAL_CONSTRAINTS WHERE CONSTRAINT_SCHEMA=?", destination) != 0 {
		t.Fatal("restore continued to install foreign keys after losing the data commit acknowledgement")
	}
	replay := send("native-mysql-restore-apply", review.Review)
	if replay.Issue == nil || replay.Issue.Code != "occupied" || replay.Issue.Outcome != postgresRestoreBeforeCreation || replay.Result != nil ||
		relay.requests.Load() != 1 || !slices.Equal(after, mysqlRecoverySnapshot(t, ctx, admin, destination)) {
		t.Fatalf("explicit retry must refuse the existing target without changing it: %+v", replay.Issue)
	}
	if !slices.Equal(before, mysqlRecoverySnapshot(t, ctx, admin, original.Database)) ||
		recoveryQuery[string](t, ctx, admin, "SELECT note FROM recoveryneighbor.sentinel WHERE id=1") != "keep neighbor" ||
		recoveryQuery[string](t, ctx, admin, "SELECT note FROM recoveryoccupied.sentinel WHERE id=1") != "keep occupied" {
		t.Fatal("the interrupted restore changed the source or an unrelated database")
	}
	t.Logf("observed one withheld data COMMIT acknowledgement, independently verified rows, and refused occupied replay in %s", time.Since(started).Round(time.Millisecond))
}
