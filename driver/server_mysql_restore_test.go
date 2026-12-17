package main

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/binary"
	"encoding/hex"
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

const mysqlRestoreFixtureSQL = `
/*M!999999\- enable the sandbox mode */
/*!40101 SET @saved_cs_client     = @@character_set_client */;
/*!50503 SET character_set_client = utf8mb4 */;
CREATE TABLE ` + "`parent` (`a` int NOT NULL,`b` bigint unsigned NOT NULL,PRIMARY KEY (`a`,`b`))" + ` ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;
SET @OLD_AUTOCOMMIT=@@AUTOCOMMIT, @@AUTOCOMMIT=0;
INSERT INTO ` + "`parent`" + ` VALUES (2,18446744073709551615);
COMMIT;
SET AUTOCOMMIT=@OLD_AUTOCOMMIT;
CREATE TABLE ` + "`odd;table` (`id` int NOT NULL,`a` int NOT NULL,`b` bigint unsigned NOT NULL," +
	"`label` varchar(128) CHECK (char_length(`label`)>0),`payload` blob,`amount` decimal(45,20)," +
	"PRIMARY KEY (`id`),KEY `child_parent` (`a`,`b`),UNIQUE KEY `unique_label` (`label`)," +
	"CONSTRAINT `child_parent` FOREIGN KEY (`a`,`b`) REFERENCES `parent` (`a`,`b`) ON UPDATE CASCADE," +
	"CONSTRAINT `positive_amount` CHECK ((`amount` >= 0) OR (`amount` IS NULL)))" + ` ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;
INSERT INTO ` + "`odd;table`" + ` VALUES (1,2,18446744073709551615,'quoted\';🌊',0x00FF80,1234567890123456789012345.12345678901234567890);
/*M!100616 SET NOTE_VERBOSITY=@OLD_NOTE_VERBOSITY */;
`

func TestMySQLRestoreParsesBoundedVendorSQL(t *testing.T) {
	plan, err := testMySQLRestorePlan(t, mysqlRestoreFixtureSQL, 2)
	if err != nil {
		t.Fatal(err)
	}
	if len(plan.tables) != 2 {
		t.Fatalf("got %d tables", len(plan.tables))
	}
	child := plan.byName["odd;table"]
	if child == nil || child.rows != 1 || child.checks != 2 || !child.indexes["unique_label"] ||
		len(child.foreignKeys) != 1 || child.foreignKeys[0].parent != "parent" ||
		strings.Contains(child.declaration, "FOREIGN KEY") {
		t.Fatalf("incorrect planned child metadata: %#v", child)
	}
	foreign := child.foreignKeys[0]
	if got := foreign.before + mysqlRestoreQualified("`destination`", foreign.parent) + foreign.after; !strings.Contains(got, "REFERENCES `destination`.`parent`") {
		t.Fatalf("incorrect scoped foreign key: %q", got)
	}
}

func TestMySQLRestoreRejectsUnexpectedSQLBeforeCreate(t *testing.T) {
	for _, unsupported := range []string{
		"USE `another`;",
		"DROP DATABASE `another`;",
		"CREATE VIEW `leak` AS SELECT 1;",
		"CREATE TABLE `a` LIKE `another`.`b`;",
		"CREATE TABLE `a` (`id` int) ENGINE=MyISAM;",
		"CREATE TABLE `a` (`id` int) ENGINE=InnoDB DATA DIRECTORY='/tmp/external';",
		"CREATE TABLE `a` (`id` int, CONSTRAINT `k` FOREIGN KEY (`id`) REFERENCES `another`.`b` (`id`)) ENGINE=InnoDB;",
		"CREATE TABLE `a` (`id` int, CONSTRAINT `k` FOREIGN KEY (`id`) REFERENCES `missing` (`id`)) ENGINE=InnoDB;",
		"CREATE TABLE `a` (`id` int, CONSTRAINT `bad` CHECK (`evil`.`fn`(`id`)=0)) ENGINE=InnoDB;",
		"CREATE TABLE `a` (`id` int DEFAULT (evil())) ENGINE=InnoDB;",
		"CREATE TABLE `a` (`id` int /* hidden */) ENGINE=InnoDB;",
		"CREATE TABLE `a` (`id` int) ENGINE=InnoDB SELECT `id` FROM `another`.`b`;",
		"INSERT INTO `another`.`parent` VALUES (2,3);",
		"INSERT INTO `parent` SELECT 2,3;",
		"INSERT INTO `parent` VALUES (2,evil());",
		"INSERT INTO `parent` VALUES (2,3) ON DUPLICATE KEY UPDATE a=3;",
		"/*!40101 DELETE FROM `another`.`b` */;",
		"\\! private client command",
		"DELIMITER `",
	} {
		if _, err := testMySQLRestorePlan(t, mysqlRestoreFixtureSQL+unsupported, 2); !errors.Is(err, errMySQLRestoreUnsupported) {
			t.Errorf("accepted unsupported statement %q: %v", unsupported, err)
		}
	}
}

func TestMySQLRestoreRejectsCaseFoldCollision(t *testing.T) {
	dump := "CREATE TABLE `a` (`id` int) ENGINE=InnoDB; CREATE TABLE `A` (`id` int) ENGINE=InnoDB;"
	if _, err := testMySQLRestorePlan(t, dump, 0); err != nil {
		t.Fatalf("mode 0 rejected byte-distinct names: %v", err)
	}
	for _, mode := range []int{1, 2} {
		if _, err := testMySQLRestorePlan(t, dump, mode); !errors.Is(err, errMySQLRestoreUnsupported) {
			t.Fatalf("mode %d allowed case-fold collision: %v", mode, err)
		}
	}
}

func TestMySQLRestoreAcceptsOnlyExactDirectGrants(t *testing.T) {
	mysqlGrants := []string{
		"GRANT USAGE ON *.* TO `writer`@`127.0.0.1`",
		"GRANT SELECT ON `maintenance`.* TO `writer`@`127.0.0.1`",
		"GRANT SELECT, INSERT, CREATE, REFERENCES, ALTER ON `destination`.* TO `writer`@`127.0.0.1`",
	}
	allowed := func(grants []string) bool {
		return mysqlRestoreGrantsAllowed(grants, "writer@127.0.0.1", "maintenance", "destination")
	}
	if !allowed(mysqlGrants) {
		t.Fatal("exact grants denied")
	}
	mariaGrants := append([]string(nil), mysqlGrants...)
	mariaGrants[0] += " IDENTIFIED BY PASSWORD '*mock' REQUIRE SSL"
	if !allowed(mariaGrants) {
		t.Fatal("MariaDB account authentication metadata denied")
	}
	for _, grant := range []string{
		"GRANT CREATE ON *.* TO `writer`@`127.0.0.1`",
		"GRANT SELECT ON `destination_%`.* TO `writer`@`127.0.0.1`",
		"GRANT CREATE ON `other`.* TO `writer`@`127.0.0.1`",
		"GRANT `extra_role` TO `writer`@`127.0.0.1`",
		"GRANT INSERT ON `maintenance`.* TO `writer`@`127.0.0.1`",
		"GRANT USAGE ON *.* TO PUBLIC",
	} {
		if allowed(append(append([]string(nil), mysqlGrants...), grant)) {
			t.Errorf("accepted grant %q", grant)
		}
	}
	for _, mutated := range []string{
		mysqlGrants[2] + " WITH GRANT OPTION",
		strings.Replace(mysqlGrants[2], "ALTER", "ALTER, DROP", 1),
		strings.Replace(mysqlGrants[2], "ALTER", "INDEX", 1),
		strings.Replace(mysqlGrants[2], "`destination`.*", "`destinatio_`.*", 1),
	} {
		if allowed([]string{mysqlGrants[0], mysqlGrants[1], mutated}) {
			t.Errorf("accepted expanded or incomplete grant %q", mutated)
		}
	}
}

func TestMySQLRestoreVerifiesWholeArchive(t *testing.T) {
	sql := []byte(mysqlRestoreFixtureSQL)
	hash := sha256.Sum256(sql)
	manifest := mysqlBackupManifest{
		Version: 1, Flavor: "mariadb", Database: "backup", CharacterSet: "utf8mb4", Collation: "utf8mb4_bin",
		SQLBytes: int64(len(sql)), SHA256: hex.EncodeToString(hash[:]),
	}
	metadata, err := json.Marshal(manifest)
	if err != nil {
		t.Fatal(err)
	}
	frame := func(raw, sql []byte) []byte {
		data := binary.BigEndian.AppendUint32([]byte(mysqlBackupMagic), uint32(len(raw)))
		return append(append(data, raw...), sql...)
	}
	staged := filepath.Join(t.TempDir(), "captured.sql")
	archive := frame(metadata, sql)
	got, digest, size, err := stageMySQLRestoreArchive(context.Background(), staged, bytes.NewReader(archive))
	if err != nil || got != manifest || digest != sha256.Sum256(archive) || size != int64(len(archive)) {
		t.Fatalf("unexpected archive capture: %v", err)
	}
	data, err := os.ReadFile(staged)
	if err != nil || !bytes.Equal(data, sql) {
		t.Fatalf("staged SQL differs: %v", err)
	}

	bad := append([]byte(nil), sql...)
	bad[len(bad)-1] ^= 1
	for _, document := range [][]byte{
		frame(metadata, bad),
		frame(metadata, append(append([]byte(nil), sql...), ' ')),
		frame(metadata, sql[:len(sql)-1]),
		frame(bytes.Replace(metadata, []byte(`"version":1`), []byte(`"version":1,"version":1`), 1), sql),
		frame(bytes.Replace(metadata, []byte(`"utf8mb4_bin"`), []byte(`"utf8mb4_"`), 1), sql),
	} {
		_, _, _, err := stageMySQLRestoreArchive(context.Background(), filepath.Join(t.TempDir(), "reject.sql"), bytes.NewReader(document))
		if !errors.Is(err, errPostgresRestoreArchive) {
			t.Errorf("invalid archive returned %v", err)
		}
	}
}

func testMySQLRestorePlan(t *testing.T, sql string, mode int) (mysqlRestorePlan, error) {
	t.Helper()
	path := filepath.Join(t.TempDir(), "archive.sql")
	if err := os.WriteFile(path, []byte(sql), 0o600); err != nil {
		t.Fatal(err)
	}
	return readMySQLRestorePlan(context.Background(), path, mode)
}
