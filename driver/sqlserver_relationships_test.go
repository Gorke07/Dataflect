package main

import (
	"context"
	"database/sql"
	"database/sql/driver"
	"encoding/json"
	"errors"
	"fmt"
	"strings"
	"testing"
)

var sqlServerRelationshipFocal = object{Schema: "Sales", Name: "Root]Table", Kind: "table"}

func TestSQLServerRelationshipsRefuseInvalidRequestBeforeTLS(t *testing.T) {
	valid := request{
		nativeInvocation: true, Operation: "object-relationships", Object: sqlServerRelationshipFocal,
		Source: source{Engine: "sqlserver", Host: "localhost", Port: 1433, Database: "fixture", User: "reader", Password: "fixture-only",
			ReadOnly: true, CACertificatePEM: "intentionally invalid fixture CA"},
	}
	for _, invalid := range []func(*request){
		func(req *request) { req.nativeInvocation = false },
		func(req *request) { req.Source.ReadOnly = false },
		func(req *request) { req.Object.Kind = "view" },
		func(req *request) { req.Object.Schema = "" },
		func(req *request) { req.Object.Name = "private\x00table" },
		func(req *request) { req.SQL = "SELECT 1" },
		func(req *request) { req.Browse = &remoteBrowse{} },
		func(req *request) { req.Parameters = map[string]queryParameter{"x": {Kind: "integer", Text: "1"}} },
		func(req *request) { req.Transfer.Path = "fixture-only" },
		func(req *request) { req.SchemaName = &req.Object.Schema },
	} {
		req := valid
		invalid(&req)
		if reply, err := execute(context.Background(), req); reply.Snapshot != nil || !errors.Is(err, errSQLServerRequest) {
			t.Fatalf("invalid relationship request reached TLS or produced a snapshot: %v", err)
		}
	}
	if _, err := execute(context.Background(), valid); nativeReadIssueCode(context.Background(), err) != "tls_failed" {
		t.Fatalf("valid request did not follow the shared verified TLS path: %v", err)
	}
}

func TestSQLServerRelationshipsAllowOnlyCompleteIncidentEdges(t *testing.T) {
	focal := sqlServerRelationshipFocal
	parent := object{Schema: "Catalog", Name: "Parents", Kind: "table"}
	child := object{Schema: "ExternalTeam", Name: "Neighbors", Kind: "table"}
	hidden := object{Schema: "Private", Name: "HiddenMapping", Kind: "table"}
	rows := [][]driver.Value{
		relationshipTestRow(10, 1, 2, focal, parent, "FK_parent", "parent_tail", "key_tail", 1, 2),
		relationshipTestRow(10, 2, 2, focal, parent, "FK_parent", "parent_head", "key_head", 1, 2),
		relationshipTestRow(20, 1, 1, child, focal, "FK_root", "root_id", "id", 0, 3),
		relationshipTestRow(30, 1, 1, focal, focal, "FK_self", "previous_id", "id", 0, 0),
		relationshipTestRow(40, 1, 2, focal, hidden, "FK_private", "public_part", "private_key_one", 1, 0),
		relationshipTestRow(40, 2, 2, focal, hidden, "FK_private", "private_part", "private_key_two", 1, 0),
	}
	rows[5][5] = false
	db := relationshipTestDatabase(t, rows)
	reply, err := dispatchSQLServerRead(context.Background(), db, &request{Operation: "object-relationships", Object: focal})
	if err != nil || reply.Snapshot == nil || !reply.Snapshot.RelationshipsLimited || reply.Snapshot.Engine != "sqlserver" || len(reply.Snapshot.Tables) != 3 {
		t.Fatalf("unexpected limited cross-schema graph: %+v, %v", reply.Snapshot, err)
	}
	tables := reply.Snapshot.Tables
	if tables[0].Object != focal || tables[1].Object != parent || tables[2].Object != child || len(tables[0].ForeignKeys) != 2 || len(tables[2].ForeignKeys) != 1 {
		t.Fatal("incorrect focal and incident peer set")
	}
	first, self, inbound := tables[0].ForeignKeys[0], tables[0].ForeignKeys[1], tables[2].ForeignKeys[0]
	if first.Name != "FK_parent" || first.TargetSchema != parent.Schema || first.Match != "NONE" || first.OnUpdate != "CASCADE" || first.OnDelete != "SET NULL" ||
		len(first.Columns) != 2 || first.Columns[0].From != "parent_tail" || *first.Columns[0].To != "key_tail" || first.Columns[1].From != "parent_head" || *first.Columns[1].To != "key_head" ||
		self.Name != "FK_self" || self.TargetName != focal.Name || inbound.TargetSchema != focal.Schema || inbound.TargetName != focal.Name || inbound.OnDelete != "SET DEFAULT" {
		t.Fatal("relationship direction, actions or composite mapping order changed")
	}
	wire, err := json.Marshal(reply)
	if err != nil || strings.Contains(string(wire), "Private") || strings.Contains(string(wire), "private_") ||
		strings.Contains(string(wire), "public_part") || strings.Contains(string(wire), "HiddenMapping") {
		t.Fatalf("withheld relationship exposed a peer or part: %v", err)
	}
}

func TestSQLServerRelationshipsScopesEmptyAndUncertainMetadata(t *testing.T) {
	focal := sqlServerRelationshipFocal
	peer := object{Schema: "Other", Name: "Peer", Kind: "table"}
	missing := relationshipTestRow(10, 1, 2, focal, peer, "incomplete", "id", "id", 0, 0)
	wrongAction := relationshipTestRow(20, 1, 1, peer, focal, "unknown_action", "id", "id", 4, 0)
	wrongEndpoint := relationshipTestRow(30, 1, 1, peer, peer, "unrelated", "id", "id", 0, 0)
	caseOnly := relationshipTestRow(40, 1, 1, peer, object{Schema: "sales", Name: focal.Name, Kind: "table"}, "wrong_case", "id", "id", 0, 0)
	empty := []driver.Value{int64(1), true, int64(0), int64(0), int64(0), false, nil, nil, nil, nil, nil, nil, nil, int64(-1), int64(-1)}
	visibleButUnprovable := append([]driver.Value(nil), empty...)
	visibleButUnprovable[1] = false
	for _, test := range []struct {
		label   string
		rows    [][]driver.Value
		limited bool
	}{
		{"confirmed empty", [][]driver.Value{empty}, false},
		{"scoped reader", [][]driver.Value{visibleButUnprovable}, true},
		{"invalid metadata", [][]driver.Value{missing, wrongAction, wrongEndpoint, caseOnly}, true},
	} {
		t.Run(test.label, func(t *testing.T) {
			snapshot, err := sqlServerRelationships(context.Background(), relationshipTestDatabase(t, test.rows), focal)
			if err != nil || snapshot.RelationshipsLimited != test.limited || len(snapshot.Tables) != 1 || len(snapshot.Tables[0].ForeignKeys) != 0 {
				t.Fatalf("incorrect empty graph or visibility: %+v, %v", snapshot, err)
			}
		})
	}
	if snapshot, err := sqlServerRelationships(context.Background(), relationshipTestDatabase(t, nil), focal); snapshot != nil || !errors.Is(err, errSQLServerObjectUnavailable) {
		t.Fatalf("inaccessible focal table should be indistinguishable from missing: %v", err)
	}
}

func TestSQLServerRelationshipsAreBounded(t *testing.T) {
	focal := sqlServerRelationshipFocal
	short := relationshipTestRow(1, 1, 1, focal, focal, "FK_self", "id", "id", 0, 0)
	rows := make([][]driver.Value, relationshipMappingLimit+1)
	for index := range rows {
		rows[index] = short
	}
	if snapshot, err := sqlServerRelationships(context.Background(), relationshipTestDatabase(t, rows), focal); err == nil || snapshot != nil {
		t.Fatal("relationship mapping sentinel was ignored")
	}
	long := object{Schema: strings.Repeat("世", 120), Name: strings.Repeat("界", 120), Kind: "table"}
	for index := range rows[:200] {
		rows[index] = relationshipTestRow(index+1, 1, 1, long, focal, strings.Repeat("世", 120), strings.Repeat("界", 120), strings.Repeat("当", 120), 0, 0)
	}
	if snapshot, err := sqlServerRelationships(context.Background(), relationshipTestDatabase(t, rows[:200]), focal); err == nil || err.Error() != relationshipSizeError().Error() || snapshot != nil {
		t.Fatalf("relationship byte limit was ignored: %v", err)
	}
}

func relationshipTestRow(id, ordinal, count int, source, target object, name, from, to string, update, delete int) []driver.Value {
	return []driver.Value{int64(1), true, int64(id), int64(ordinal), int64(count), true,
		source.Schema, source.Name, target.Schema, target.Name, name, from, to, int64(update), int64(delete)}
}

func relationshipTestDatabase(t *testing.T, rows [][]driver.Value) *sql.DB {
	t.Helper()
	db := sql.OpenDB(sqlServerStructureMock(func(statement string, args []driver.NamedValue) (driver.Rows, error) {
		if statement != fmt.Sprintf(sqlServerRelationshipQuery, relationshipMappingLimit+1) {
			t.Fatal("relationships must use the bounded fixed catalog query")
		}
		assertSQLServerStructureArgs(t, args, 0, sqlServerRelationshipFocal)
		return newSQLServerStructureRows(15, rows...), nil
	}))
	t.Cleanup(func() { _ = db.Close() })
	return db
}
