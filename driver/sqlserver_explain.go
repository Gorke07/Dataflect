package main

import (
	"context"
	"database/sql"
	"encoding/xml"
	"errors"
	"io"
	"math"
	"strconv"
	"strings"
)

const (
	sqlServerShowplanOn       = "SET SHOWPLAN_XML ON"
	sqlServerShowplanOff      = "SET SHOWPLAN_XML OFF"
	sqlServerShowplanSpace    = "http://schemas.microsoft.com/sqlserver/2004/07/showplan"
	sqlServerShowplanMaxBytes = 256 * 1024
	sqlServerShowplanMaxDepth = 128
	sqlServerShowplanMaxRows  = 200
)

var errSQLServerShowplan = errors.New("SQL Server did not return a supported estimated query plan.")

type sqlServerPlanConnection interface {
	queryer
	ExecContext(context.Context, string, ...any) (sql.Result, error)
}

func runSQLServerExplain(ctx context.Context, conn sqlServerPlanConnection, plan sqlServerSelect) (response, error) {
	plan.item.Kind = "table"
	before, err := readSQLServerSelectTable(ctx, conn, plan.item)
	if err != nil {
		return response{}, err
	}
	columns, err := sqlServerBrowseColumns(ctx, conn, plan.item)
	if err != nil {
		return response{}, err
	}
	statement, args, _, _, err := buildSQLServerSelect(plan, columns)
	if err != nil {
		return response{}, err
	}
	batch, err := sqlServerShowplanBatch(statement, args)
	if err != nil {
		return response{}, err
	}
	// These SET commands must be separate batches on the same physical
	// connection. Execute only the validated, reconstructed SELECT in between.
	if _, err := conn.ExecContext(ctx, sqlServerShowplanOn); err != nil {
		return response{}, err
	}
	result, readErr := readSQLServerShowplan(ctx, conn, batch)
	_, offErr := conn.ExecContext(ctx, sqlServerShowplanOff)
	if readErr != nil {
		return response{}, readErr
	}
	if offErr != nil {
		return response{}, offErr
	}
	after, err := readSQLServerSelectTable(ctx, conn, plan.item)
	if err != nil {
		return response{}, err
	}
	if !before.matches(after) {
		return response{}, errSQLServerUnsupportedSelect
	}
	return response{Grid: result}, nil
}

func readSQLServerShowplan(ctx context.Context, conn queryer, statement string) (*grid, error) {
	rows, err := conn.QueryContext(ctx, statement)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	columns, err := rows.Columns()
	if err != nil {
		return nil, err
	}
	if len(columns) != 1 || !rows.Next() {
		if err := rows.Err(); err != nil {
			return nil, err
		}
		return nil, errSQLServerShowplan
	}
	var document string
	if err := rows.Scan(&document); err != nil {
		return nil, errSQLServerShowplan
	}
	result, err := summarizeSQLServerShowplan(document)
	if err != nil {
		return nil, err
	}
	if rows.Next() || rows.NextResultSet() {
		return nil, errSQLServerShowplan
	}
	if err := rows.Err(); err != nil {
		return nil, err
	}
	return result, rows.Close()
}

func summarizeSQLServerShowplan(document string) (*grid, error) {
	if len(document) == 0 || len(document) > sqlServerShowplanMaxBytes {
		return nil, errSQLServerShowplan
	}
	decoder := xml.NewDecoder(strings.NewReader(strings.TrimPrefix(document, "\ufeff")))
	decoder.CharsetReader = func(encoding string, decoded io.Reader) (io.Reader, error) {
		// go-mssqldb has already decoded the SQL Server Unicode value.
		if strings.EqualFold(encoding, "utf-16") || strings.EqualFold(encoding, "utf-16le") {
			return decoded, nil
		}
		return nil, errSQLServerShowplan
	}
	result := grid{Columns: []string{"Node", "Parent", "Physical operator", "Logical operator", "Estimated rows", "Estimated subtree cost"}}
	type ancestor struct {
		depth int
		id    string
	}
	var ancestors []ancestor
	seenNodes := make(map[string]bool)
	var depth, statement, plan int
	var rootSeen, statementSeen, planSeen, declarationSeen bool
	for {
		token, err := decoder.Token()
		if err == io.EOF {
			break
		}
		if err != nil {
			return nil, errSQLServerShowplan
		}
		switch token := token.(type) {
		case xml.StartElement:
			depth++
			if depth > sqlServerShowplanMaxDepth || token.Name.Space != sqlServerShowplanSpace {
				return nil, errSQLServerShowplan
			}
			if depth == 1 {
				if rootSeen || token.Name.Local != "ShowPlanXML" {
					return nil, errSQLServerShowplan
				}
				rootSeen = true
			}
			switch token.Name.Local {
			case "StmtSimple":
				if statementSeen || sqlServerShowplanAttribute(token, "StatementType") != "SELECT" {
					return nil, errSQLServerShowplan
				}
				statement, statementSeen = depth, true
			case "QueryPlan":
				if planSeen || statement == 0 || depth != statement+1 {
					return nil, errSQLServerShowplan
				}
				plan, planSeen = depth, true
			case "RunTimeInformation", "RunTimeCountersPerThread", "QueryTimeStats", "WaitStats", "RunTimePartitionSummary":
				return nil, errSQLServerShowplan
			case "RelOp":
				if plan == 0 || len(result.Rows) == sqlServerShowplanMaxRows || len(ancestors) == 0 && len(result.Rows) != 0 {
					return nil, errSQLServerShowplan
				}
				parent := value{Kind: "null"}
				if len(ancestors) > 0 {
					parent = value{Kind: "text", Text: ancestors[len(ancestors)-1].id}
				}
				row := sqlServerShowplanRow(token, parent)
				if row == nil || seenNodes[row[0].Text] {
					return nil, errSQLServerShowplan
				}
				seenNodes[row[0].Text] = true
				ancestors = append(ancestors, ancestor{depth, row[0].Text})
				result.Rows = append(result.Rows, row)
			}
		case xml.EndElement:
			if depth == statement {
				statement = 0
			}
			if depth == plan {
				plan = 0
			}
			if len(ancestors) > 0 && ancestors[len(ancestors)-1].depth == depth {
				ancestors = ancestors[:len(ancestors)-1]
			}
			depth--
		case xml.Directive:
			return nil, errSQLServerShowplan
		case xml.ProcInst:
			if token.Target != "xml" || depth != 0 || rootSeen || declarationSeen {
				return nil, errSQLServerShowplan
			}
			declarationSeen = true
		case xml.CharData:
			if depth == 0 && strings.TrimSpace(string(token)) != "" {
				return nil, errSQLServerShowplan
			}
		}
	}
	if depth != 0 || len(result.Rows) == 0 {
		return nil, errSQLServerShowplan
	}
	return &result, nil
}

func sqlServerShowplanAttribute(element xml.StartElement, name string) string {
	var found string
	var seen bool
	for _, attribute := range element.Attr {
		if attribute.Name.Space == "" && attribute.Name.Local == name {
			if seen {
				return ""
			}
			found, seen = attribute.Value, true
		}
	}
	return found
}

func sqlServerShowplanRow(element xml.StartElement, parent value) []value {
	id := sqlServerShowplanAttribute(element, "NodeId")
	number, err := strconv.ParseUint(id, 10, 31)
	if err != nil || strconv.FormatUint(number, 10) != id {
		return nil
	}
	row := []value{{Kind: "text", Text: id}, parent}
	for _, name := range []string{"PhysicalOp", "LogicalOp"} {
		operator := sqlServerShowplanAttribute(element, name)
		if operator == "" || len(operator) > 80 || strings.IndexFunc(operator, func(character rune) bool {
			return character < ' ' || character > '~'
		}) != -1 {
			return nil
		}
		row = append(row, value{Kind: "text", Text: operator})
	}
	for _, name := range []string{"EstimateRows", "EstimatedTotalSubtreeCost"} {
		text := sqlServerShowplanAttribute(element, name)
		if len(text) > 40 || strings.ContainsAny(text, "_xXpP") {
			return nil
		}
		estimate, err := strconv.ParseFloat(text, 64)
		if err != nil || estimate < 0 || math.IsInf(estimate, 0) || math.IsNaN(estimate) {
			return nil
		}
		row = append(row, value{Kind: "text", Text: text})
	}
	return row
}
