package main

import (
	"context"
	"crypto/sha256"
	"database/sql"
	"encoding/binary"
	"encoding/hex"
	"math"
	"strconv"
	"strings"
)

const sqliteCopyFormat = "sqlite-jsonl"

func checkSQLiteCopyColumns(columns []column) error {
	for _, field := range columns {
		if field.Generated || field.Identity || strings.Contains(strings.ToLower(field.Default.String), "nextval(") {
			return &nativeImportIssue{Code: "target_unavailable"}
		}
		switch jsonlSQLType("postgres", field) {
		case "BIGINT", "DOUBLE PRECISION", "TEXT", "BYTEA":
		default:
			return &nativeImportIssue{Code: "target_unavailable"}
		}
	}
	return nil
}

func checkSQLiteCopyMapping(in *nativeImportInput, names []string, mapped []column, total int) error {
	// resolveNativeImportMapping has already proven membership and uniqueness.
	if len(in.Mapping) != len(names) || len(in.Mapping) != total || len(mapped) != total ||
		(in.SourceTypes != nil && len(in.SourceTypes) != total) {
		return &nativeImportIssue{Code: "invalid_mapping"}
	}
	for i, pair := range in.Mapping {
		if in.SourceTypes == nil {
			// Older clients send no declared types and only support matching names.
			if pair.Source != pair.Target {
				return &nativeImportIssue{Code: "invalid_mapping"}
			}
		} else if in.SourceTypes[pair.Source] != jsonlSQLType("postgres", mapped[i]) {
			return &nativeImportIssue{Code: "invalid_mapping"}
		}
	}
	return nil
}

func matchedSQLiteCopyDigest(digest string) string {
	sum := sha256.Sum256([]byte("codeyard-sqlite-copy-already-matches-v1\x00" + digest))
	return hex.EncodeToString(sum[:])
}

// PostgreSQL's binary record representation carries each field's type OID,
// length (−1 for NULL), and exact bytes. Hashing this representation preserves
// signed zero, empty strings/blobs, and all 64 bits of integers. Multiplicities
// make the comparison independent of row order without losing duplicate rows.
type sqliteCopyRows map[[sha256.Size]byte]int

func (rows sqliteCopyRows) add(binding nativeImportBinding, args []any) error {
	record := binary.BigEndian.AppendUint32(nil, uint32(len(args)))
	for i, arg := range args {
		var oid uint32
		var data []byte
		var err error
		s, _ := arg.(string) // PostgreSQL import arguments are text-encoded.
		switch jsonlSQLType("postgres", binding.fields[i]) {
		case "BIGINT":
			oid = 20
			if arg != nil {
				var n int64
				n, err = strconv.ParseInt(s, 10, 64)
				data = binary.BigEndian.AppendUint64(nil, uint64(n))
			}
		case "DOUBLE PRECISION":
			oid = 701
			if arg != nil {
				var n float64
				n, err = strconv.ParseFloat(s, 64)
				data = binary.BigEndian.AppendUint64(nil, math.Float64bits(n))
			}
		case "TEXT":
			oid, data = 25, []byte(s)
		case "BYTEA":
			oid = 17
			if arg != nil {
				data, err = hex.DecodeString(strings.TrimPrefix(s, "\\x"))
			}
		default:
			return &nativeImportIssue{Code: "invalid_mapping"}
		}
		if err != nil {
			return &nativeImportIssue{Code: "invalid_value"}
		}
		record = binary.BigEndian.AppendUint32(record, oid)
		if arg == nil {
			record = binary.BigEndian.AppendUint32(record, math.MaxUint32)
		} else {
			record = binary.BigEndian.AppendUint32(record, uint32(len(data)))
			record = append(record, data...)
		}
	}
	rows[sha256.Sum256(record)]++
	return nil
}

// Callers hold the target table's write lock for the entire apply, including
// this comparison, insertion and verification. Preview only reads a snapshot.
func (expected sqliteCopyRows) matches(ctx context.Context, tx *sql.Tx, item object, fields []column) (bool, error) {
	names := make([]string, len(fields))
	for i, field := range fields {
		names[i] = quote("postgres", field.Name)
	}
	statement := "SELECT pg_catalog.sha256(pg_catalog.record_send(ROW(" + strings.Join(names, ",") + "))) FROM ONLY " + qualified("postgres", item) + " LIMIT " + strconv.Itoa(nativeImportMaxRows+1)
	rows, err := tx.QueryContext(ctx, statement)
	if err != nil {
		return false, nativeImportTargetError(ctx)
	}
	defer rows.Close()
	seen := make(sqliteCopyRows)
	for rows.Next() {
		var sum []byte
		if err := rows.Scan(&sum); err != nil || len(sum) != sha256.Size {
			return false, nativeImportTargetError(ctx)
		}
		key := [sha256.Size]byte(sum)
		seen[key]++
		if seen[key] > expected[key] {
			return false, &nativeImportIssue{Code: "conflict"}
		}
	}
	if err := rows.Err(); err != nil {
		return false, nativeImportTargetError(ctx)
	}
	if len(seen) == 0 {
		return false, nil
	}
	for key, count := range expected {
		if seen[key] != count {
			return false, &nativeImportIssue{Code: "conflict"}
		}
	}
	return true, nil
}
