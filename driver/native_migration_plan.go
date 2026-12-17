package main

import (
	"crypto/sha256"
	"encoding/hex"
	"maps"
	"reflect"
	"slices"
	"strings"
)

func nativeMigrationWitness(proof *migrationAppendProof) string {
	if proof == nil {
		return ""
	}
	hash := sha256.New()
	hash.Write([]byte("codeyard-native-migration-append-v1"))
	hash.Write([]byte(proof.Structure))
	for _, column := range proof.Columns {
		hash.Write([]byte(column.Declaration))
	}
	return hex.EncodeToString(hash.Sum(nil))
}

func nativeMigrationComplete(snapshot *catalogSnapshot) bool {
	return snapshot != nil && snapshot.ScopeComplete != nil && *snapshot.ScopeComplete && !snapshot.RelationshipsLimited
}

func nativeMigrationSameKeys(left, right catalogTable) bool {
	keys := func(table catalogTable) map[string]catalogForeignKey {
		items := make(map[string]catalogForeignKey, len(table.ForeignKeys))
		for _, key := range table.ForeignKeys {
			if key.TargetSchema == table.Object.Schema {
				key.TargetSchema = ""
			}
			items[key.Name] = key
		}
		return items
	}
	return maps.EqualFunc(keys(left), keys(right), func(a, b catalogForeignKey) bool { return reflect.DeepEqual(a, b) })
}

func nativeMigrationSameColumns(left, right []catalogColumn) bool {
	return slices.EqualFunc(left, right, func(a, b catalogColumn) bool { return reflect.DeepEqual(a, b) })
}

func nativeMigrationTableMap(snapshot *catalogSnapshot) map[string]catalogTable {
	tables := make(map[string]catalogTable, len(snapshot.Tables))
	for _, table := range snapshot.Tables {
		tables[table.Object.Name] = table
	}
	return tables
}

func nativeMigrationCompatibleObjects(want, got catalogTable) bool {
	return want.Object.Kind == got.Object.Kind && len(got.Limitations) == 0 && len(want.Limitations) == 0 && nativeMigrationSameKeys(want, got)
}

func nativeMigrationTableEqual(want, got catalogTable) bool {
	return nativeMigrationSameColumns(want.Columns, got.Columns) && maps.Equal(want.Facets, got.Facets) &&
		reflect.DeepEqual(want.MigrationAppend, got.MigrationAppend) && reflect.DeepEqual(want.MigrationIndexes, got.MigrationIndexes)
}

func nativeMigrationPostimage(source, target *catalogSnapshot, touched []string) bool {
	if !nativeMigrationComplete(source) || !nativeMigrationComplete(target) {
		return false
	}
	desired, current := nativeMigrationTableMap(source), nativeMigrationTableMap(target)
	for _, name := range touched {
		want, sourceExists := desired[name]
		got, targetExists := current[name]
		if !sourceExists || !targetExists || !nativeMigrationCompatibleObjects(want, got) || !nativeMigrationTableEqual(want, got) {
			return false
		}
	}
	return true
}

func planNativeMigration(source, target *catalogSnapshot, submitted []nativeMigrationStep, touched []string) ([]string, error) {
	if !nativeMigrationComplete(source) || !nativeMigrationComplete(target) {
		return nil, &nativeDataIssue{"unsupported_plan"}
	}
	desired, current := nativeMigrationTableMap(source), nativeMigrationTableMap(target)
	statements := make([]string, 0, len(submitted))
	for _, name := range touched {
		want, sourceExists := desired[name]
		got, targetExists := current[name]
		if !sourceExists || !targetExists {
			return nil, &nativeDataIssue{"stale"}
		}
		if !nativeMigrationCompatibleObjects(want, got) {
			return nil, &nativeDataIssue{"unsupported_plan"}
		}
		steps, err := nativeMigrationAdditions(want, got)
		if err != nil {
			return nil, err
		}
		offset := len(statements)
		if len(steps) > len(submitted)-offset || !slices.Equal(steps, submitted[offset:offset+len(steps)]) {
			return nil, &nativeDataIssue{"stale"}
		}
		for _, step := range steps {
			datatype := nativeMigrationColumnType(step.AddType, step.DataType)
			attributes := ""
			if step.AddDefault != "" {
				attributes = " NOT NULL DEFAULT " + step.AddDefault
			}
			item := qualified("postgres", object{Schema: target.SchemaName, Name: name})
			statements = append(statements, "ALTER TABLE ONLY "+item+" ADD COLUMN "+quote("postgres", step.Column)+" "+datatype+attributes+";")
		}
	}
	if len(statements) != len(submitted) {
		return nil, &nativeDataIssue{"stale"}
	}
	return statements, nil
}

func nativeMigrationAdditions(want, got catalogTable) ([]nativeMigrationStep, error) {
	a, b := want.MigrationAppend, got.MigrationAppend
	n := len(got.Columns)
	if want.Object.Kind != "table" || len(want.Columns) <= n || !nativeMigrationSameColumns(want.Columns[:n], got.Columns) ||
		a == nil || b == nil || a.Structure != b.Structure || len(a.Columns) != len(want.Columns) || len(b.Columns) != n ||
		!slices.EqualFunc(a.Columns[:n], b.Columns, func(a, b migrationAppendColumn) bool { return a.Name == b.Name && a.Declaration == b.Declaration }) {
		return nil, &nativeDataIssue{"unsupported_plan"}
	}
	facets := maps.Clone(want.Facets)
	steps := make([]nativeMigrationStep, 0, len(want.Columns)-n)
	sourceWitness, targetWitness := nativeMigrationWitness(a), nativeMigrationWitness(b)
	for i, proof := range a.Columns[n:] {
		column := want.Columns[n+i]
		step := nativeMigrationStep{want.Object.Name, column.Name, proof.AddType, column.Type, proof.AddDefault, sourceWitness, targetWitness}
		if proof.Name != column.Name || nativeMigrationColumnType(step.AddType, step.DataType) == "" || column.PrimaryKey != 0 {
			return nil, &nativeDataIssue{"unsupported_plan"}
		}
		if proof.AddDefaultConstraint != "" {
			key := "constraint " + proof.AddDefaultConstraint
			if proof.AddDefault == "" || facets[key] == "" {
				return nil, &nativeDataIssue{"unsupported_plan"}
			}
			delete(facets, key)
		}
		if step.AddDefault != "" {
			if column.Nullable || column.Default == nil || postgresAppendSignedDefault(*column.Default, step.AddType) != step.AddDefault {
				return nil, &nativeDataIssue{"unsupported_plan"}
			}
		} else if !column.Nullable || column.Default != nil {
			return nil, &nativeDataIssue{"unsupported_plan"}
		}
		steps = append(steps, step)
	}
	if !maps.Equal(facets, got.Facets) {
		return nil, &nativeDataIssue{"unsupported_plan"}
	}
	return steps, nil
}

var nativeMigrationPGTypes = map[string][2]string{
	"pg_boolean": {"boolean", "bool"}, "pg_smallint": {"smallint", "int2"},
	"pg_integer": {"integer", "int4"}, "pg_bigint": {"bigint", "int8"},
	"pg_real": {"real", "float4"}, "pg_double_precision": {"double precision", "float8"},
	"pg_bytea": {"bytea", "bytea"}, "pg_date": {"date", "date"},
	"pg_uuid": {"uuid", "uuid"}, "pg_json": {"json", "json"}, "pg_jsonb": {"jsonb", "jsonb"},
}

func nativeMigrationColumnType(tag, dataType string) string {
	if types, ok := nativeMigrationPGTypes[tag]; ok && dataType == types[0] {
		return "pg_catalog." + types[1]
	}
	switch tag {
	case "pg_numeric":
		args, ok := mysqlAppendTypeArguments(dataType, "numeric(")
		p, s, found := strings.Cut(args, ",")
		precision, valid := mysqlAppendTypeNumber(p, 1, 1000)
		if _, scaleOK := mysqlAppendTypeNumber(s, 0, precision); ok && found && valid && scaleOK {
			return "pg_catalog.numeric(" + args + ")"
		}
	case "pg_timestamp", "pg_timestamptz":
		name, suffix := "timestamp", " without time zone"
		if tag == "pg_timestamptz" {
			name, suffix = "timestamptz", " with time zone"
		}
		spelling, ok := strings.CutSuffix(dataType, suffix)
		if !ok {
			return ""
		}
		if spelling == "timestamp" {
			return "pg_catalog." + name
		}
		args, ok := mysqlAppendTypeArguments(spelling, "timestamp(")
		if _, valid := mysqlAppendTypeNumber(args, 0, 6); ok && valid {
			return "pg_catalog." + name + "(" + args + ")"
		}
	}
	return ""
}
