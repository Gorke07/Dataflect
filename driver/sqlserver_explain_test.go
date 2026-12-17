package main

import (
	"bytes"
	"context"
	"database/sql"
	"database/sql/driver"
	"encoding/json"
	"errors"
	"reflect"
	"strings"
	"testing"
	"time"
)

const sqlServerTestShowplanHead = `<ShowPlanXML xmlns="http://schemas.microsoft.com/sqlserver/2004/07/showplan"><BatchSequence><Batch><Statements><StmtSimple StatementType="SELECT" StatementText="private query"><QueryPlan>`
const sqlServerTestShowplanTail = `</QueryPlan></StmtSimple></Statements></Batch></BatchSequence></ShowPlanXML>`
const sqlServerTestShowplanRoot = `<RelOp NodeId="0" PhysicalOp="Top" LogicalOp="Top" EstimateRows="1E+00" EstimatedTotalSubtreeCost="0.003"`
const sqlServerTestShowplan = sqlServerTestShowplanHead + sqlServerTestShowplanRoot + `><Top><RelOp NodeId="1" PhysicalOp="Index Seek" LogicalOp="Index Seek" EstimateRows="1" EstimatedTotalSubtreeCost="0.002"/><ParameterList><ColumnReference ParameterCompiledValue="private parameter"/></ParameterList></Top></RelOp>` + sqlServerTestShowplanTail

func TestSQLServerShowplanReturnsOnlyBoundedOperatorDetails(t *testing.T) {
	result, err := summarizeSQLServerShowplan("\ufeff" + `<?xml version="1.0" encoding="utf-16"?>` + sqlServerTestShowplan)
	columns := []string{"Node", "Parent", "Physical operator", "Logical operator", "Estimated rows", "Estimated subtree cost"}
	if err != nil || !reflect.DeepEqual(result.Columns, columns) || result.MoreRows || len(result.Rows) != 2 ||
		result.Rows[0][1] != (value{Kind: "null"}) || result.Rows[1][1] != (value{Kind: "text", Text: "0"}) ||
		result.Rows[1][2].Text != "Index Seek" || result.Rows[0][4].Text != "1E+00" {
		t.Fatalf("unexpected operator graph: %+v (%v)", result, err)
	}
	reply, err := json.Marshal(result)
	if err != nil || bytes.Contains(reply, []byte("private")) || bytes.Contains(reply, []byte("ShowPlanXML")) {
		t.Fatalf("plan details included private text: %s (%v)", reply, err)
	}
}

func TestSQLServerShowplanRefusesMalformedOrOversizedResults(t *testing.T) {
	for name, document := range map[string]string{
		"wrong namespace": strings.Replace(sqlServerTestShowplan, sqlServerShowplanSpace, "urn:wrong", 1),
		"non-select":      strings.Replace(sqlServerTestShowplan, `StatementType="SELECT"`, `StatementType="UPDATE"`, 1),
		"actual plan":     strings.Replace(sqlServerTestShowplan, "<Top>", "<Top><RunTimeInformation/>", 1),
		"runtime timings": strings.Replace(sqlServerTestShowplan, "<Top>", "<Top><QueryTimeStats/>", 1),
		"malformed":       sqlServerTestShowplan[:len(sqlServerTestShowplan)-1],
		"duplicate node":  strings.Replace(sqlServerTestShowplan, `NodeId="1"`, `NodeId="0"`, 1),
		"duplicate attr":  strings.Replace(sqlServerTestShowplan, `NodeId="1"`, `NodeId="" NodeId="1"`, 1),
		"nonfinite cost":  strings.Replace(sqlServerTestShowplan, `"0.003"`, `"NaN"`, 1),
		"wrong row type":  "7",
		"second root":     sqlServerTestShowplan + sqlServerTestShowplan,
		"xml directive":   "<!DOCTYPE ShowPlanXML>" + sqlServerTestShowplan,
		"deep XML":        sqlServerTestShowplanHead + strings.Repeat("<x>", sqlServerShowplanMaxDepth) + strings.Repeat("</x>", sqlServerShowplanMaxDepth) + sqlServerTestShowplanTail,
		"oversized XML":   sqlServerTestShowplan + strings.Repeat(" ", sqlServerShowplanMaxBytes),
	} {
		t.Run(name, func(t *testing.T) {
			if result, err := summarizeSQLServerShowplan(document); result != nil || !errors.Is(err, errSQLServerShowplan) {
				t.Fatalf("invalid document produced a result: %+v (%v)", result, err)
			}
		})
	}
}

type sqlServerShowplanTestConnection struct {
	queryer
	exec func(string, []any) (sql.Result, error)
}

func (conn sqlServerShowplanTestConnection) ExecContext(_ context.Context, statement string, args ...any) (sql.Result, error) {
	return conn.exec(statement, args)
}

func TestSQLServerExplainKeepsShowplanOnOneSessionWithoutFallback(t *testing.T) {
	plan, _, err := prepareSQLServerSelect("SELECT id FROM fixture.items WHERE id = {{key}}", map[string]queryParameter{"key": {Kind: "integer", Text: "42"}})
	if err != nil {
		t.Fatal(err)
	}
	denied := errors.New("fixture SHOWPLAN denied")
	for _, test := range []struct {
		name, document string
		onErr, offErr  error
		afterID        int64
		want           error
		sequence       string
	}{
		{"success", sqlServerTestShowplan, nil, nil, 1, nil, "table columns on plan off table"},
		{"on failure", "", denied, nil, 1, denied, "table columns on"},
		{"off failure", sqlServerTestShowplan, nil, denied, 1, denied, "table columns on plan off"},
		{"invalid document", "42", nil, nil, 1, errSQLServerShowplan, "table columns on plan off"},
		{"changed table", sqlServerTestShowplan, nil, nil, 2, errSQLServerUnsupportedSelect, "table columns on plan off table"},
	} {
		t.Run(test.name, func(t *testing.T) {
			var sequence []string
			identity := int64(1)
			instant := time.Unix(12345, 0).UTC()
			db := sql.OpenDB(sqlServerStructureMock(func(statement string, args []driver.NamedValue) (driver.Rows, error) {
				switch {
				case statement == sqlServerSelectLocalTable:
					sequence = append(sequence, "table")
					rows := newSQLServerStructureRows(3, []driver.Value{identity, instant, instant})
					identity = test.afterID
					return rows, nil
				case strings.HasPrefix(statement, "SELECT TOP (4097)"):
					sequence = append(sequence, "columns")
					return newSQLServerStructureRows(6, []driver.Value{"id", int64(127), int64(19), int64(0), int64(1), true}), nil
				default:
					sequence = append(sequence, "plan")
					if !strings.Contains(statement, " WHERE [cy_src].[id] = CONVERT(bigint,42)") || len(args) != 0 {
						t.Fatalf("expected one reconstructed SELECT batch without RPC arguments, got %s %v", statement, args)
					}
					return newSQLServerStructureRows(1, []driver.Value{test.document}), nil
				}
			}))
			defer db.Close()
			conn := sqlServerShowplanTestConnection{db, func(statement string, args []any) (sql.Result, error) {
				if len(args) != 0 {
					t.Fatalf("SHOWPLAN SET must be a standalone batch: %q, %v", statement, args)
				}
				switch statement {
				case sqlServerShowplanOn:
					sequence = append(sequence, "on")
					return nil, test.onErr
				case sqlServerShowplanOff:
					sequence = append(sequence, "off")
					return nil, test.offErr
				default:
					t.Fatalf("unexpected Exec %q", statement)
					return nil, nil
				}
			}}
			reply, err := runSQLServerExplain(context.Background(), conn, plan)
			if !errors.Is(err, test.want) || strings.Join(sequence, " ") != test.sequence || (reply.Grid != nil) != (test.want == nil) {
				t.Fatalf("unexpected estimate result %+v (%v), sequence %v", reply, err, sequence)
			}
		})
	}
}

func TestSQLServerExplainIngressAndParameterDiscovery(t *testing.T) {
	const source = `"source":{"engine":"sqlserver","host":"127.0.0.1","port":1433,"database":"fixture","user":"reader","password":"fixture-only","read_only":true,"ca_certificate_pem":"invalid certificate"}`
	const statement = `"sql":"SELECT id FROM fixture.items WHERE id = {{key}}"`
	const request = `{"operation":"explain",` + source + `,` + statement
	for _, test := range []struct{ name, body, reply string }{
		{"discovery", request + `}`, `{"required_parameters":["key"]}`},
		{"missing parameters", request + `,"parameters":{"other":{"kind":"integer","text":"42"}}}`, `{"native_read_issue":{"code":"syntax_error"}}`},
		{"duplicate", request + `,"parameters":{"key":{"kind":"integer","text":"42"},"key":{"kind":"integer","text":"7"}}}`, `{"error":"Invalid database request."}`},
		{"trailing", request + `}{}`, `{"error":"Invalid database request."}`},
		{"wrong shape", request + `,"object":{"schema":"fixture","name":"items","kind":"table"}}`, `{"error":"Invalid database request."}`},
		{"write SQL", `{"operation":"explain",` + source + `,"sql":"UPDATE fixture.items SET id = 9"}`, `{"native_read_issue":{"code":"syntax_error"}}`},
	} {
		t.Run(test.name, func(t *testing.T) {
			var output bytes.Buffer
			if status := runDriver([]string{nativeProtocolFlag, "explain"}, strings.NewReader(test.body), &output); status != 0 ||
				output.String() != nativeProtocolBanner+test.reply+"\n" {
				t.Fatalf("unexpected explain ingress status %d: %q", status, &output)
			}
		})
	}
}
