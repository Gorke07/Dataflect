package main

import (
	"strings"
	"testing"
)

func TestMigrationSignedDefaultRejectsUnprovedDeclarations(t *testing.T) {
	value := "-7"
	plain := catalogColumn{Type: "smallint", Default: &value, Options: `["", "", null]`}
	for _, fixture := range []struct {
		declaration string
		metadata    catalogColumn
	}{
		{"smallint NOT NULL DEFAULT '-7'", catalogColumn{Type: "smallint", Default: &value, Options: `["DEFAULT_GENERATED", "", null]`}},
		{"smallint NOT NULL DEFAULT '-7'", catalogColumn{Type: "smallint", Default: &value, Options: `["", "1 + 2", null]`}},
		{"smallint NOT NULL DEFAULT '-7'", catalogColumn{Type: "smallint", Default: &value, Options: `["", null, null]`}},
		{"smallint NOT NULL DEFAULT '-8'", plain},
		{"smallint NOT NULL DEFAULT -07", plain},
		{"smallint NOT NULL DEFAULT (-7)", plain},
		{"smallint NOT NULL DEFAULT '-7' COMMENT 'extra'", plain},
		{"smallint unsigned NOT NULL DEFAULT '-7'", plain},
		{"bigint NOT NULL DEFAULT '-7'", plain},
	} {
		if kind, value := mysqlAppendSignedDefault(fixture.declaration, "8.4.13", fixture.metadata); kind != "" || value != "" {
			t.Errorf("%s returned unproved %s DEFAULT %s", fixture.declaration, kind, value)
		}
	}
	for _, fixture := range []struct{ expression, tag string }{
		{"32768", "pg_smallint"}, {"'-32769'::integer", "pg_smallint"}, {"'-2147483649'::bigint", "pg_integer"},
		{"'9223372036854775808'::bigint", "pg_bigint"}, {"'-7'::bigint", "pg_bigint"},
		{"7 + 0", "pg_integer"}, {"'7'::integer", "pg_integer"}, {"07", "pg_integer"}, {"7", "pg_numeric"},
	} {
		if value := postgresAppendSignedDefault(fixture.expression, fixture.tag); value != "" {
			t.Errorf("%s %s returned unproved %q", fixture.tag, fixture.expression, value)
		}
	}
}

func TestMySQLNativeMigrationProofSeparatesExistingColumnsAndTableClauses(t *testing.T) {
	ddl := "CREATE TABLE `quoted``t` (\n" +
		"  `id` bigint NOT NULL,\n" +
		"  `name` varchar(100) DEFAULT 'comma, ) comment /*' COMMENT 'a ''b',\n" +
		"  PRIMARY KEY (`id`),\n" +
		"  CONSTRAINT `ck` CHECK (length(`name`) > 0)\n" +
		") ENGINE=InnoDB DEFAULT CHARSET=utf8mb4"
	base := catalogTable{Object: object{Name: "quoted`t", Kind: "table"},
		Columns: []catalogColumn{{Name: "id", PrimaryKey: 1}, {Name: "name", Nullable: true}}}
	old, err := mysqlAppendProof(&base, ddl, "8.4.13", false, true)
	if err != nil || old == nil || len(old.Columns) != 2 {
		t.Fatalf("proof=%+v err=%v", old, err)
	}
	base.Columns = append(base.Columns,
		catalogColumn{Name: "score", Nullable: true},
		catalogColumn{Name: "added", Nullable: true},
		catalogColumn{Name: "required", Nullable: false},
		catalogColumn{Name: "weighted", Nullable: true},
	)
	desiredDDL := strings.Replace(ddl, "  PRIMARY KEY", "  `score` int DEFAULT NULL,\n  `added` date DEFAULT NULL,\n"+
		"  `required` int NOT NULL,\n  `weighted` int DEFAULT '3',\n  PRIMARY KEY", 1)
	desired, err := mysqlAppendProof(&base, desiredDDL, "8.4.13", false, true)
	if err != nil || desired == nil || len(desired.Columns) != 6 {
		t.Fatalf("proof=%+v err=%v", desired, err)
	}
	if desired.Structure != old.Structure || old.Columns[0] != desired.Columns[0] || old.Columns[1] != desired.Columns[1] {
		t.Fatalf("unrelated declarations changed: %+v -> %+v", old, desired)
	}
	if desired.Columns[2].AddType != "mysql_integer" || desired.Columns[3].AddType != "mysql_date" ||
		desired.Columns[4].AddType != "" || desired.Columns[5].AddType != "" {
		t.Fatalf("unexpected append whitelist: %+v", desired.Columns)
	}
	changedDDL := strings.Replace(desiredDDL, "length(`name`) > 0", "length(`name`) > 1", 1)
	changed, err := mysqlAppendProof(&base, changedDDL, "8.4.13", false, true)
	if err != nil || changed == nil || changed.Structure == old.Structure {
		t.Fatalf("changed constraint survived proof: %+v (%v)", changed, err)
	}
	changedDDL = strings.Replace(desiredDDL, "varchar(100)", "varchar(101)", 1)
	changed, err = mysqlAppendProof(&base, changedDDL, "8.4.13", false, true)
	if err != nil || changed == nil || changed.Columns[1].Declaration == old.Columns[1].Declaration {
		t.Fatalf("changed existing column survived proof: %+v (%v)", changed, err)
	}
}

func TestMySQLNativeMigrationRefusesUnverifiedDDLAndTypes(t *testing.T) {
	for _, ddl := range []string{
		"CREATE TABLE `t` (`id` int DEFAULT NULL) ENGINE=MyISAM",
		"CREATE TABLE `t` (`id` int DEFAULT NULL) ENGINE=InnoDB /* partition option */",
		"CREATE TABLE `t` (`id` int /*! 80000 INVISIBLE */ DEFAULT NULL) ENGINE=InnoDB",
		"CREATE TABLE `other` (`id` int DEFAULT NULL) ENGINE=InnoDB",
		"CREATE TABLE `t` (`id` int DEFAULT 'unterminated) ENGINE=InnoDB",
	} {
		if _, _, ok := mysqlAppendClauses(ddl, "t", false, true); ok {
			t.Errorf("accepted unverified DDL %q", ddl)
		}
	}
	for _, declaration := range []string{
		"bigint unsigned DEFAULT NULL", "int DEFAULT 0", "int DEFAULT NULL COMMENT 'x'", "int(9) DEFAULT NULL", "varchar(10) DEFAULT NULL",
	} {
		if addType := mysqlPlainNullableAppend(declaration, "11.8.10-MariaDB", ""); addType != "" {
			t.Errorf("accepted type declaration %q as %q", declaration, addType)
		}
	}
	if addType := mysqlPlainNullableAppend("int(11) DEFAULT NULL", "11.8.10-MariaDB", "int(11)"); addType != "mysql_integer" {
		t.Fatalf("MariaDB native int default width rejected: %q", addType)
	}
}

func TestMySQLNativeMigrationRequiresCanonicalPrecisionAndNullability(t *testing.T) {
	for _, fixture := range []struct {
		declaration, columnType, expected string
	}{
		{"decimal(1,0) DEFAULT NULL", "decimal(1,0)", "mysql_decimal"},
		{"decimal(65,30) DEFAULT NULL", "decimal(65,30)", "mysql_decimal"},
		{"datetime DEFAULT NULL", "datetime", "mysql_datetime"},
		{"datetime(6) DEFAULT NULL", "datetime(6)", "mysql_datetime"},
		{"timestamp NULL DEFAULT NULL", "timestamp", "mysql_timestamp"},
		{"timestamp(3) NULL DEFAULT NULL", "timestamp(3)", "mysql_timestamp"},
		{"timestamp(3) DEFAULT NULL", "timestamp(3)", ""},
		{"timestamp(3) NULL DEFAULT current_timestamp(3)", "timestamp(3)", ""},
		{"timestamp(3) NULL DEFAULT NULL ON UPDATE CURRENT_TIMESTAMP(3)", "timestamp(3)", ""},
		{"datetime(0) DEFAULT NULL", "datetime(0)", ""},
		{"datetime(7) DEFAULT NULL", "datetime(7)", ""},
		{"decimal(66,30) DEFAULT NULL", "decimal(66,30)", ""},
		{"decimal(65,31) DEFAULT NULL", "decimal(65,31)", ""},
		{"decimal(1,2) DEFAULT NULL", "decimal(1,2)", ""},
		{"decimal(1,-1) DEFAULT NULL", "decimal(1,-1)", ""},
		{"decimal(01,0) DEFAULT NULL", "decimal(01,0)", ""},
		{"decimal(3,2) DEFAULT NULL", "decimal(3,1)", ""},
		{"decimal(3,2) unsigned DEFAULT NULL", "decimal(3,2) unsigned", ""},
		{"decimal(3,2) DEFAULT NULL COMMENT 'note'", "decimal(3,2)", ""},
	} {
		t.Run(fixture.declaration, func(t *testing.T) {
			if got := mysqlPlainNullableAppend(fixture.declaration, "8.4.13", fixture.columnType); got != fixture.expected {
				t.Errorf("type %q: promise %q, want %q", fixture.columnType, got, fixture.expected)
			}
		})
	}
}
