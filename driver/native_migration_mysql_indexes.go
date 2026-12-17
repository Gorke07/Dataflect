package main

import (
	"context"
	"crypto/sha256"
	"database/sql"
	"encoding/hex"
	"encoding/json"
	"slices"
	"strings"
)

const mysqlMigrationIndexFacetPrefix = "index "

func mysqlMigrationIndexProof(table *catalogTable, ddl, dialect string, ansiQuotes, escape bool) (*migrationIndexesProof, error) {
	clauses, suffix, ok := mysqlAppendClauses(ddl, table.Object.Name, ansiQuotes, escape)
	if !ok {
		return nil, nil
	}
	proof := &migrationIndexesProof{Indexes: []migrationIndex{}, Definitions: map[string]string{}}
	usedNames := map[string]bool{"primary": true}
	primaryDeclared := false
	nonIndexes := []string{}
	columnNames := make(map[string]bool, len(table.Columns))
	for _, column := range table.Columns {
		columnNames[column.Name] = true
	}
	for _, clause := range clauses {
		if _, _, column := mysqlDDLIdentifier(clause, ansiQuotes); column {
			continue
		}
		name, body, kind, index := mysqlSecondaryIndexClause(clause, ansiQuotes)
		if !index {
			if !mysqlKnownNonSecondaryClause(clause, ansiQuotes) {
				return nil, nil
			}
			primaryDeclared = primaryDeclared || strings.HasPrefix(clause, "PRIMARY KEY ")
			nonIndexes = append(nonIndexes, clause)
			continue
		}
		folded := strings.ToLower(name)
		if !mysqlMigrationIndexName(name) || usedNames[folded] {
			return nil, nil
		}
		usedNames[folded] = true
		digest := sha256.Sum256([]byte(clause))
		proof.Definitions[name] = hex.EncodeToString(digest[:])
		if kind == "KEY " {
			if columns := mysqlSimpleIndexColumns(body, ansiQuotes, columnNames); columns != nil {
				proof.Indexes = append(proof.Indexes, migrationIndex{Name: name, Columns: columns})
			}
		}
	}

	facets, positions, ok := mysqlMigrationIndexFacets(table, proof.Definitions, primaryDeclared)
	if !ok {
		return nil, nil
	}
	proof.Indexes = slices.DeleteFunc(proof.Indexes, func(index migrationIndex) bool {
		return len(positions[index.Name]) != len(index.Columns)
	})
	slices.SortFunc(proof.Indexes, func(left, right migrationIndex) int { return strings.Compare(left.Name, right.Name) })
	structure, err := mysqlMigrationStructure(dialect, suffix, nonIndexes, facets)
	if err != nil {
		return nil, err
	}
	proof.Structure = structure
	return proof, nil
}

func mysqlSecondaryIndexClause(clause string, ansiQuotes bool) (name, body, kind string, ok bool) {
	for _, prefix := range []string{"KEY ", "UNIQUE KEY ", "FULLTEXT KEY ", "SPATIAL KEY "} {
		if suffix, matches := strings.CutPrefix(clause, prefix); matches {
			name, body, quoted := mysqlDDLIdentifier(suffix, ansiQuotes)
			return name, body, prefix, quoted && body != ""
		}
	}
	return "", "", "", false
}

func mysqlKnownNonSecondaryClause(clause string, ansiQuotes bool) bool {
	if strings.HasPrefix(clause, "PRIMARY KEY ") || strings.HasPrefix(clause, "CHECK ") || strings.HasPrefix(clause, "CHECK(") {
		return true
	}
	if rest, constraint := strings.CutPrefix(clause, "CONSTRAINT "); constraint {
		_, body, quoted := mysqlDDLIdentifier(rest, ansiQuotes)
		return quoted && (strings.HasPrefix(body, "FOREIGN KEY ") || strings.HasPrefix(body, "CHECK ") || strings.HasPrefix(body, "CHECK("))
	}
	return false
}

func mysqlMigrationIndexName(name string) bool {
	if len(name) == 0 || len(name) > 64 || strings.TrimSpace(name) != name {
		return false
	}
	for _, char := range name {
		if char < ' ' || char > '~' {
			return false
		}
	}
	return true
}

func mysqlSimpleIndexColumns(body string, ansiQuotes bool, columns map[string]bool) []string {
	rest, ok := strings.CutPrefix(body, "(")
	if !ok {
		return nil
	}
	parts := []string{}
	used := map[string]bool{}
	for {
		name, suffix, quoted := mysqlDDLIdentifier(strings.TrimSpace(rest), ansiQuotes)
		if !quoted || !columns[name] || used[name] {
			return nil
		}
		parts = append(parts, name)
		used[name] = true
		if suffix == ")" {
			return parts
		}
		rest, ok = strings.CutPrefix(suffix, ",")
		if !ok {
			return nil
		}
	}
}

// The exact names and ordinals in SHOW CREATE and the STATISTICS facet set
// must agree. Complex index details stay hashed for cross-endpoint comparison.
func mysqlMigrationIndexFacets(table *catalogTable, definitions map[string]string, primary bool) (map[string]string, map[string]map[int]bool, bool) {
	nonSecondary := make(map[string]string, len(table.Facets))
	positions := map[string]map[int]bool{}
	for facet, digest := range table.Facets {
		if facet == "object definition" {
			continue
		}
		payload, index := strings.CutPrefix(facet, mysqlMigrationIndexFacetPrefix)
		if !index {
			nonSecondary[facet] = digest
			continue
		}
		var parts []json.RawMessage
		var name string
		var position int
		if json.Unmarshal([]byte(payload), &parts) != nil || len(parts) != 2 ||
			json.Unmarshal(parts[0], &name) != nil || json.Unmarshal(parts[1], &position) != nil ||
			position < 1 || position > catalogRecordLimit || name == "" || digest == "" {
			return nil, nil, false
		}
		_, secondary := definitions[name]
		if !(name == "PRIMARY" && primary) && !secondary {
			return nil, nil, false
		}
		if positions[name] == nil {
			positions[name] = map[int]bool{}
		}
		if positions[name][position] {
			return nil, nil, false
		}
		positions[name][position] = true
	}
	if primary && len(positions["PRIMARY"]) == 0 {
		return nil, nil, false
	}
	for name := range definitions {
		if len(positions[name]) == 0 {
			return nil, nil, false
		}
	}
	for _, keys := range positions {
		for position := range keys {
			if position > len(keys) {
				return nil, nil, false
			}
		}
	}
	return nonSecondary, positions, true
}

type mysqlVerifiedIndex struct {
	index   *migrationIndex
	matched []bool
}

func mysqlVerifyMigrationIndexKeys(ctx context.Context, tx *sql.Tx, schema string, snapshot *catalogSnapshot, present map[string]bool) error {
	eligible := map[string]map[string]*mysqlVerifiedIndex{}
	records := 0
	for i := range snapshot.Tables {
		table := &snapshot.Tables[i]
		proof := table.MigrationIndexes
		if proof == nil {
			continue
		}
		records += len(proof.Definitions)
		for j := range proof.Indexes {
			index := &proof.Indexes[j]
			records += 1 + len(index.Columns)
			if eligible[table.Object.Name] == nil {
				eligible[table.Object.Name] = map[string]*mysqlVerifiedIndex{}
			}
			eligible[table.Object.Name][index.Name] = &mysqlVerifiedIndex{index, make([]bool, len(index.Columns))}
		}
		if records > catalogRecordLimit {
			dropMigrationIndexes(snapshot)
			return nil
		}
	}
	if len(eligible) == 0 {
		return nil
	}
	conditions := " AND s.NON_UNIQUE=1 AND BINARY s.INDEX_TYPE='BTREE' AND BINARY s.COLLATION='A' AND s.SUB_PART IS NULL AND BINARY s.INDEX_COMMENT=''"
	if present["STATISTICS.IS_VISIBLE"] {
		conditions += " AND BINARY s.IS_VISIBLE='YES'"
	}
	if present["STATISTICS.EXPRESSION"] {
		conditions += " AND s.EXPRESSION IS NULL"
	}
	if present["STATISTICS.IGNORED"] {
		conditions += " AND BINARY s.IGNORED='NO'"
	}
	rows, err := tx.QueryContext(ctx, `SELECT s.TABLE_NAME,s.INDEX_NAME,s.SEQ_IN_INDEX,s.COLUMN_NAME,
		CONCAT('index ',JSON_ARRAY(s.INDEX_NAME,s.SEQ_IN_INDEX)),JSON_ARRAY(`+mysqlNativeIndexFields(present)+`)
		FROM INFORMATION_SCHEMA.STATISTICS s WHERE s.TABLE_SCHEMA=DATABASE() AND BINARY s.TABLE_SCHEMA=BINARY ?`+
		conditions+" LIMIT 25001", schema)
	if err != nil {
		return err
	}
	defer rows.Close()
	byName := make(map[string]*catalogTable, len(snapshot.Tables))
	for i := range snapshot.Tables {
		table := &snapshot.Tables[i]
		byName[table.Object.Name] = table
	}
	for count := 0; rows.Next(); count++ {
		if count == catalogRecordLimit {
			dropMigrationIndexes(snapshot)
			return rows.Err()
		}
		var table, name, facet, description string
		var column sql.NullString
		var position int
		if err := rows.Scan(&table, &name, &position, &column, &facet, &description); err != nil {
			return err
		}
		verified := eligible[table][name]
		if verified == nil || position < 1 || position > len(verified.matched) || !column.Valid || verified.index.Columns[position-1] != column.String {
			continue
		}
		digest := sha256.Sum256([]byte(description))
		verified.matched[position-1] = byName[table].Facets[facet] == hex.EncodeToString(digest[:])
	}
	if err := rows.Err(); err != nil {
		return err
	}
	for name, indexes := range eligible {
		proof := byName[name].MigrationIndexes
		proof.Indexes = slices.DeleteFunc(proof.Indexes, func(index migrationIndex) bool {
			return slices.Contains(indexes[index.Name].matched, false)
		})
	}
	return nil
}
