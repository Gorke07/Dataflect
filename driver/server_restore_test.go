package main

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/binary"
	"encoding/json"
	"errors"
	"io"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/jackc/pgx/v5/pgconn"
)

func TestPostgresRestoreReviewDigestBindsExactInputs(t *testing.T) {
	config := source{Engine: "postgres", Host: "db.example", Port: 5432, Database: "maintenance", User: "actor",
		ReadOnly: true, Password: "private", CACertificatePEM: "test CA"}
	identity := postgresRestoreIdentity{DatabaseOID: 32, RoleOID: 96, ServerVersion: 170002}
	archive := postgresRestoreArchive{digest: sha256.Sum256([]byte("archive"))}
	review := postgresRestoreReview{Destination: "New database", Environment: "development", Bytes: 48, Objects: 1}

	digest := postgresRestoreDigest(config, identity, archive, review)
	if !validNativeTransferDigest(digest) {
		t.Fatalf("invalid digest: %s", digest)
	}
	config.ReadOnly = false
	config.Password = "rotated"
	if changed := postgresRestoreDigest(config, identity, archive, review); changed != digest {
		t.Fatal("password rotation or read-only flag changed receipt")
	}

	for _, change := range []struct {
		name   string
		change func(*source, *postgresRestoreIdentity, *postgresRestoreArchive, *postgresRestoreReview)
	}{
		{"host", func(s *source, _ *postgresRestoreIdentity, _ *postgresRestoreArchive, _ *postgresRestoreReview) {
			s.Host = "other.example"
		}},
		{"TLS CA", func(s *source, _ *postgresRestoreIdentity, _ *postgresRestoreArchive, _ *postgresRestoreReview) {
			s.CACertificatePEM = "another CA"
		}},
		{"role OID", func(_ *source, i *postgresRestoreIdentity, _ *postgresRestoreArchive, _ *postgresRestoreReview) {
			i.RoleOID++
		}},
		{"archive", func(_ *source, _ *postgresRestoreIdentity, a *postgresRestoreArchive, _ *postgresRestoreReview) {
			a.digest[0] ^= 1
		}},
		{"destination", func(_ *source, _ *postgresRestoreIdentity, _ *postgresRestoreArchive, r *postgresRestoreReview) {
			r.Destination = "new database"
		}},
		{"environment", func(_ *source, _ *postgresRestoreIdentity, _ *postgresRestoreArchive, r *postgresRestoreReview) {
			r.Environment = "staging"
		}},
	} {
		t.Run(change.name, func(t *testing.T) {
			s, i, a, r := config, identity, archive, review
			change.change(&s, &i, &a, &r)
			if got := postgresRestoreDigest(s, i, a, r); got == digest {
				t.Fatal("changed input retained the same digest")
			}
		})
	}
}

func TestPostgresRestorePolicyRequiresMaintenanceAndDestination(t *testing.T) {
	path := filepath.Join(t.TempDir(), "database-policy.json")
	const rules = `{"version":2,"allowed_write_environments":["development","staging"],"endpoints":[
		{"engine":"postgres","host":"localhost","port":5432,"database":"maintenance","environment":"development"},
		{"engine":"postgres","host":"localhost","port":5432,"database":"new destination","environment":"development"},
		{"engine":"postgres","host":"localhost","port":5432,"database":"prod","environment":"production"},
		{"engine":"postgres","host":"localhost","port":5432,"database":"staging","environment":"staging"}
	]}`
	if err := os.WriteFile(path, []byte(rules), 0o600); err != nil {
		t.Fatal(err)
	}
	t.Setenv("DATAFLECT_DATABASE_POLICY", path)
	maintenance := source{Engine: "postgres", Host: "localhost", Port: 5432, Database: "maintenance"}
	target := maintenance
	target.Database = "new destination"

	policy, err := currentDatabasePolicy()
	if err != nil || !policy.allows(maintenance, "development") || !policy.allows(target, "development") {
		t.Skip("system policy restricts the local fixture")
	}
	if err := authorizePostgresRestore(maintenance, target, "development"); err != nil {
		t.Fatal(err)
	}
	for _, name := range []string{"New destination", "prod", "staging", "unlisted"} {
		denied := target
		denied.Database = name
		if err := authorizePostgresRestore(maintenance, denied, "development"); !errors.Is(err, errDatabasePolicyDenied) {
			t.Errorf("destination %q was not denied: %v", name, err)
		}
	}
	maintenance.Database = "unlisted maintenance"
	if err := authorizePostgresRestore(maintenance, target, "development"); !errors.Is(err, errDatabasePolicyDenied) {
		t.Errorf("unlisted maintenance was not denied: %v", err)
	}
}

func TestPostgresRestoreCreationErrorDistinguishesUnknown(t *testing.T) {
	for _, tc := range []struct {
		err     error
		outcome postgresRestoreOutcome
		wantErr error
	}{
		{&pgconn.PgError{Code: "42P04", Message: "secret"}, postgresRestoreBeforeCreation, errPostgresRestoreOccupied},
		{&pgconn.PgError{Code: "42501", Message: "secret"}, postgresRestoreBeforeCreation, errPostgresRestorePermissions},
		{context.Canceled, postgresRestoreUnknown, errPostgresRestoreFailed},
		{io.ErrUnexpectedEOF, postgresRestoreUnknown, errPostgresRestoreFailed},
	} {
		outcome, err := classifyPostgresRestoreCreation(tc.err)
		if outcome != tc.outcome || !errors.Is(err, tc.wantErr) || strings.Contains(err.Error(), "secret") {
			t.Errorf("unexpected creation classification %s, %v", outcome, err)
		}
	}
}

func TestPostgresRestoreSystemTrustRejectsOlderToolsBeforeStaging(t *testing.T) {
	if recoveryRequiresExplicitCA {
		t.Skip("Windows recovery always requires an explicit CA")
	}
	path := filepath.Join(t.TempDir(), "database-policy.json")
	if err := os.WriteFile(path, []byte(`{"version":1,"allowed_write_environments":["development"]}`), 0o600); err != nil {
		t.Fatal(err)
	}
	t.Setenv("DATAFLECT_DATABASE_POLICY", path)
	maintenance := source{Engine: "postgres", Host: "127.0.0.1", Port: 1, Database: "maintenance", User: "actor"}
	target := maintenance
	target.Database = "new_destination"
	if err := authorizePostgresRestore(maintenance, target, "development"); err != nil {
		t.Skip("system policy restricts the disposable fixture")
	}
	tool := filepath.Join(t.TempDir(), "pg_restore")
	if err := os.WriteFile(tool, []byte("#!/bin/sh\nprintf '%s\\n' 'pg_restore (PostgreSQL) 15.17'\n"), 0o700); err != nil {
		t.Fatal(err)
	}
	review := postgresRestoreReview{Destination: target.Database, Environment: "development", Digest: strings.Repeat("a", 64)}
	archive := strings.NewReader("not a PostgreSQL archive")
	length := archive.Len()
	result, err := restorePostgresBackupWithTools(context.Background(), maintenance, archive, review, func() (postgresTools, error) {
		return postgresTools{restore: tool}, nil
	})
	if !errors.Is(err, errPostgresToolsUnavailable) || nativePostgresRestoreIssueCode(err) != "tools_unavailable" ||
		result.Outcome != postgresRestoreBeforeCreation || archive.Len() != length {
		t.Fatalf("old libpq did not reject the restore before staging: %v, %v", result, err)
	}
}

func TestNativePostgresRestoreFraming(t *testing.T) {
	const sourceJSON = `"source":{"engine":"postgres","host":"localhost","port":5432,"database":"maintenance","user":"actor","read_only":true}`
	const review = `{"operation":"native-postgres-restore-review",` + sourceJSON + `,"destination":"X","environment":"development"}`
	const archive = "PGDMP\x00\xFF"

	input := restoreTestFrame(review, archive)
	request, err := decodeNativeServerRestoreRequest(input, "postgres")
	remaining, readErr := io.ReadAll(input)
	if err != nil || readErr != nil || request.operation != nativePostgresRestoreReview ||
		request.destination != "X" || request.source.Database != "maintenance" ||
		string(remaining) != archive {
		t.Fatalf("metadata or archive framing failed: %#v, %v, %v", request, err, readErr)
	}

	for _, bad := range []string{
		`null`, `{}`, review + `{}`,
		strings.Replace(review, `"destination":"X"`, `"destination":"X","destination":"Y"`, 1),
		strings.Replace(review, `"destination":"X"`, `"Destination":"X"`, 1),
		strings.Replace(review, `"destination":"X"`, `"destination":null`, 1),
		strings.Replace(review, `"destination":"X"`, `"destination":"\uD800"`, 1),
		strings.Replace(review, `"destination":"X"`, "\"destination\":\"\xff\"", 1),
		strings.Replace(review, `"read_only":true`, `"read_only":false`, 1),
		strings.Replace(review, `"read_only":true`, `"read_only":true,"password":null`, 1),
		strings.Replace(review, `"read_only":true`, `"read_only":true,"engine":"postgres"`, 1),
		strings.Replace(review, `"destination":"X"`, `"destination":"X","review":null`, 1),
	} {
		if _, err := decodeNativeServerRestoreRequest(restoreTestFrame(bad, archive), "postgres"); !errors.Is(err, errPostgresRestoreInvalid) {
			t.Errorf("accepted invalid frame %q: %v", bad, err)
		}
	}
	if _, err := decodeNativeServerRestoreRequest(restoreTestFrame(strings.Repeat(" ", nativePostgresRestoreHeaderLimit+1), ""), "postgres"); !errors.Is(err, errPostgresRestoreInvalid) {
		t.Errorf("accepted oversized header: %v", err)
	}
	mysql := strings.NewReplacer("native-postgres-restore-review", "native-mysql-restore-review", `"postgres"`, `"mysql"`).Replace(review)
	if req, err := decodeNativeServerRestoreRequest(restoreTestFrame(mysql, archive), "mysql"); err != nil || req.source.Engine != "mysql" {
		t.Fatalf("valid MySQL restore wire refused: %v", err)
	}
	if _, err := decodeNativeServerRestoreRequest(restoreTestFrame(mysql, archive), "postgres"); !errors.Is(err, errPostgresRestoreInvalid) {
		t.Fatalf("MySQL restore wire accepted for PostgreSQL: %v", err)
	}
}

func TestNativePostgresRestoreApplyReceiptValidation(t *testing.T) {
	const apply = `{"operation":"native-postgres-restore-apply","source":{"engine":"postgres"},"destination":"X","environment":"development","review":{
		"destination":"X","environment":"development","digest":"` +
		"af5995cb861a7139a5521cf4004ae74b6482b250c72e5b991f642594e2756c50" +
		`","bytes":1024,"objects":0}}`
	request, err := decodeNativeServerRestoreRequest(restoreTestFrame(apply, ""), "postgres")
	if err != nil || request.review == nil || request.review.Objects != 0 {
		t.Fatalf("valid empty-TOC receipt rejected: %v", err)
	}
	for _, bad := range []string{
		strings.Replace(apply, `,"objects":0`, "", 1),
		strings.Replace(apply, `"objects":0`, `"objects":-1`, 1),
		strings.Replace(apply, `"objects":0`, `"objects":0,"extra":false`, 1),
		strings.Replace(apply, `"bytes":1024`, `"bytes":2147483648`, 1),
		strings.Replace(apply, `"destination":"X"`, `"destination":"Y"`, 1),
		strings.Replace(apply, `"environment":"development"`, `"environment":"staging"`, 1),
	} {
		if _, err := decodeNativeServerRestoreRequest(restoreTestFrame(bad, ""), "postgres"); !errors.Is(err, errPostgresRestoreInvalid) {
			t.Errorf("accepted invalid receipt %q: %v", bad, err)
		}
	}
}

func TestNativePostgresRestoreSafeIssues(t *testing.T) {
	var output bytes.Buffer
	if err := runNativeServerRestore(context.Background(), strings.NewReader("sensitive invalid frame"), &output, "postgres"); err != nil {
		t.Fatal(err)
	}
	if got, want := output.String(), "{\"issue\":{\"code\":\"invalid_request\",\"outcome\":\"before_creation\"}}\n"; got != want {
		t.Fatalf("unexpected reply %q", got)
	}
	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	output.Reset()
	if err := runNativeServerRestore(ctx, strings.NewReader(""), &output, "postgres"); err != nil {
		t.Fatal(err)
	}
	receipt := getNativeServerRestoreReply(ctx, strings.NewReader(""), "postgres")
	var wire nativePostgresRestoreReply
	if err := json.Unmarshal(output.Bytes(), &wire); err != nil || wire.Issue == nil ||
		receipt.Issue == nil || *wire.Issue != *receipt.Issue || wire.Issue.Code != "cancelled" {
		t.Fatalf("unexpected cancellation reply %q", output.String())
	}
}

func TestNativePostgresRestoreSuccessReceiptJSON(t *testing.T) {
	review := postgresRestoreReview{Destination: "new", Environment: "development", Digest: "digest", Bytes: 10}
	result := postgresRestoreResult{Outcome: postgresRestoreRestored}
	for _, tc := range []struct {
		reply nativePostgresRestoreReply
		json  string
	}{
		{nativePostgresRestoreReply{Review: &review}, `{"review":{"destination":"new","environment":"development","digest":"digest","bytes":10,"objects":0}}`},
		{nativePostgresRestoreReply{Result: &result}, `{"result":{"outcome":"restored","objects":0}}`},
	} {
		data, err := json.Marshal(tc.reply)
		if err != nil || string(data) != tc.json {
			t.Errorf("unexpected reply %s, %v", data, err)
		}
	}
}

func restoreTestFrame(metadata, tail string) *bytes.Reader {
	length := binary.BigEndian.AppendUint32(nil, uint32(len(metadata)))
	return bytes.NewReader(append(append(length, metadata...), tail...))
}
