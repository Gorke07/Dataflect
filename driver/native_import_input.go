package main

import (
	"bytes"
	"context"
	"encoding/csv"
	"encoding/json"
	"errors"
	"io"
	"regexp"
	"strings"
	"time"
	"unicode/utf8"
)

type nativeImportInputWalker struct {
	ctx      context.Context
	fields   []string
	rows     int
	onFields func([]string) error
	onRow    func(int, []any) error
}

// The first pass validates every record, including unmapped source cells.
// Applying walks the same immutable decoded input again.
func walkNativeImport(ctx context.Context, format string, data []byte, fields func([]string) error, row func(int, []any) error) ([]string, int, error) {
	walker := nativeImportInputWalker{ctx: ctx, onFields: fields, onRow: row}
	var err error
	if format == "csv" {
		err = walker.csv(data)
	} else {
		err = walker.jsonl(data)
	}
	if err != nil {
		return nil, 0, err
	}
	if walker.rows == 0 {
		return nil, 0, &nativeImportIssue{Code: "invalid_document"}
	}
	return walker.fields, walker.rows, nil
}

func (walker *nativeImportInputWalker) acceptFields(fields []string) error {
	if len(fields) == 0 {
		return &nativeImportIssue{Code: "invalid_document"}
	}
	if len(fields) > transferMaxFields {
		return &nativeImportIssue{Code: "limit"}
	}
	seen := make(map[string]bool, len(fields))
	for i, name := range fields {
		if !validBrowseColumnName(name) || seen[name] {
			return &nativeImportIssue{Code: "invalid_document", Field: i + 1}
		}
		seen[name] = true
	}
	walker.fields = fields
	if walker.onFields != nil {
		return walker.onFields(fields)
	}
	return nil
}

func (walker *nativeImportInputWalker) acceptRow(fields []any) error {
	walker.rows++
	if walker.rows > nativeImportMaxRows {
		return &nativeImportIssue{Code: "limit", Row: walker.rows}
	}
	if walker.onRow != nil {
		return walker.onRow(walker.rows, fields)
	}
	return nil
}

func (walker *nativeImportInputWalker) csv(data []byte) error {
	reader := csv.NewReader(bytes.NewReader(data))
	reader.ReuseRecord = true
	header, err := reader.Read()
	if err != nil || len(header) == 0 {
		return &nativeImportIssue{Code: "invalid_document"}
	}
	header = append([]string(nil), header...)
	header[0] = strings.TrimPrefix(header[0], "\uFEFF")
	if err := walker.acceptFields(header); err != nil {
		return err
	}
	values := make([]any, len(header))
	for {
		if err := walker.ctx.Err(); err != nil {
			return err
		}
		record, err := reader.Read()
		if errors.Is(err, io.EOF) {
			return nil
		}
		if err != nil || len(record) != len(header) {
			return &nativeImportIssue{Code: "invalid_document", Row: walker.rows + 1}
		}
		for i, cell := range record {
			values[i], err = decodeCSVCell(cell)
			if err != nil {
				return &nativeImportIssue{Code: "invalid_document", Row: walker.rows + 1, Field: i + 1}
			}
		}
		if err := walker.acceptRow(values); err != nil {
			return err
		}
	}
}

func (walker *nativeImportInputWalker) jsonl(data []byte) error {
	var values []any
	for len(data) > 0 {
		if err := walker.ctx.Err(); err != nil {
			return err
		}
		line, rest, _ := bytes.Cut(data, []byte{'\n'})
		data = rest
		record, err := parseJSONLImportRecord(line)
		if err != nil {
			return &nativeImportIssue{Code: "invalid_document", Row: walker.rows + 1}
		}
		if walker.rows == 0 {
			if err := walker.acceptFields(record.keys); err != nil {
				return err
			}
			values = make([]any, len(record.keys))
		}
		if len(record.fields) != len(walker.fields) {
			return &nativeImportIssue{Code: "invalid_document", Row: walker.rows + 1}
		}
		for i, name := range walker.fields {
			value, ok := record.fields[name]
			if !ok {
				return &nativeImportIssue{Code: "invalid_document", Row: walker.rows + 1, Field: i + 1}
			}
			values[i] = value
		}
		if err := walker.acceptRow(values); err != nil {
			return err
		}
	}
	return nil
}

type nativeImportBinding struct {
	engine        string
	fields        []column
	source        []int
	timestampZone *time.Location
}

func nativeImportRequired(field column) bool {
	return !field.Generated && !field.Identity && strings.EqualFold(field.Nullable, "No") && !field.Default.Valid
}

func nativeImportTargetFields(engine string, columns []column) ([]nativeImportTargetField, error) {
	if len(columns) == 0 || len(columns) > transferMaxFields {
		return nil, &nativeImportIssue{Code: "target_unavailable"}
	}
	out := []nativeImportTargetField{}
	seen := make(map[string]bool, len(columns))
	for _, column := range columns {
		if !validBrowseColumnName(column.Name) || seen[column.Name] || column.Type == "" || len(column.Type) > 4096 ||
			!utf8.ValidString(column.Type) || strings.ContainsRune(column.Type, 0) {
			return nil, &nativeImportIssue{Code: "target_unavailable"}
		}
		seen[column.Name] = true
		if !column.Generated && nativeImportTypeSupported(engine, column) {
			out = append(out, nativeImportTargetField{column.Name, column.Type, nativeImportRequired(column)})
		} else if nativeImportRequired(column) {
			return nil, &nativeImportIssue{Code: "target_unavailable"}
		}
	}
	if len(out) == 0 {
		return nil, &nativeImportIssue{Code: "target_unavailable"}
	}
	return out, nil
}

func resolveNativeImportMapping(engine string, mapping []nativeImportMapping, input []string, columns []column) (nativeImportBinding, error) {
	resolved := nativeImportBinding{engine: engine, fields: make([]column, 0, len(mapping)), source: make([]int, 0, len(mapping))}
	source := make(map[string]int, len(input))
	for i, name := range input {
		source[name] = i
	}
	target := make(map[string]column, len(columns))
	for _, column := range columns {
		target[column.Name] = column
	}
	usedSource, usedTarget := map[string]bool{}, map[string]bool{}
	for _, pair := range mapping {
		index, exists := source[pair.Source]
		field, targetExists := target[pair.Target]
		if !exists || !targetExists || field.Generated || !nativeImportTypeSupported(engine, field) || usedSource[pair.Source] || usedTarget[pair.Target] {
			issue := &nativeImportIssue{Code: "invalid_mapping"}
			if exists {
				issue.Field = index + 1
			}
			return nativeImportBinding{}, issue
		}
		usedSource[pair.Source], usedTarget[pair.Target] = true, true
		resolved.fields = append(resolved.fields, field)
		resolved.source = append(resolved.source, index)
	}
	for _, field := range columns {
		if nativeImportRequired(field) && !usedTarget[field.Name] {
			return nativeImportBinding{}, &nativeImportIssue{Code: "missing_required"}
		}
	}
	return resolved, nil
}

func (binding nativeImportBinding) bind(format string, row int, values []any, samples bool) ([]any, []value, error) {
	args := make([]any, len(binding.fields))
	var sample []value
	if samples {
		sample = make([]value, min(nativeImportSampleLimit, len(binding.fields)))
	}
	for i, field := range binding.fields {
		index := binding.source[i]
		item := values[index]
		var err error
		if format == "csv" {
			item, err = nativeImportCSVType(binding.engine, field, item)
		}
		if err == nil {
			switch binding.engine {
			case "postgres":
				item = legacyPostgresImportTime(field, item)
			case "mysql":
				item, err = mysqlImportTimestamp(field, item, binding.timestampZone)
			}
		}
		if err == nil {
			err = validateNativeImportScalar(binding.engine, field, item)
		}
		if err == nil {
			args[i], err = bindJSONLImportValue(binding.engine, field, item)
		}
		if err != nil {
			return nil, nil, &nativeImportIssue{Code: "invalid_value", Row: row, Field: index + 1}
		}
		if i < len(sample) {
			sample[i] = nativeImportSampleCell(item)
		}
	}
	return args, sample, nil
}

var mysqlImportOffsetTimestamp = regexp.MustCompile(`^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}(\.[0-9]{1,9})?(Z|[+-]([01][0-9]|2[0-3]):[0-5][0-9])$`)

func mysqlImportTimestamp(field column, item any, zone *time.Location) (any, error) {
	text, ok := item.(string)
	if !ok || jsonlSQLType("mysql", field) != "TIMESTAMP" || !mysqlImportOffsetTimestamp.MatchString(text) {
		return item, nil
	}
	// Both vendors interpret the bound wall time in this same session. An
	// explicit instant is representable only with a proven fixed session zone.
	stamp, err := time.Parse(time.RFC3339Nano, text)
	if err != nil || zone == nil || stamp.Year() == 0 || strings.HasSuffix(text, "-00:00") {
		return nil, errors.New("the timestamp needs a valid offset and fixed destination time zone")
	}
	return stamp.In(zone).Format("2006-01-02 15:04:05.999999999"), nil
}

func legacyPostgresImportTime(field column, item any) any {
	text, ok := item.(string)
	if !ok || !strings.HasSuffix(text, "Z") {
		return item
	}
	// Earlier exports serialized PG date and wall time values as UTC timestamps.
	switch jsonlSQLType("postgres", field) {
	case "DATE":
		if date, ok := strings.CutSuffix(text, "T00:00:00Z"); ok {
			return date
		}
	case "TIMESTAMP", "TIMESTAMP WITHOUT TIME ZONE":
		if legacy, err := time.Parse(time.RFC3339Nano, text); err == nil && legacy.Format(time.RFC3339Nano) == text {
			return strings.TrimSuffix(text, "Z")
		}
	}
	return item
}

func nativeImportCSVType(engine string, field column, item any) (any, error) {
	text, ok := item.(string)
	if !ok {
		return item, nil
	}
	base := jsonlSQLType(engine, field)
	if jsonlIntegerBits(base) != 0 || jsonlFloatBits(base) != 0 || base == "NUMERIC" || base == "DECIMAL" {
		number := json.Number(text)
		if text == "" {
			return nil, errors.New("empty numeric cell")
		}
		if _, err := json.Marshal(number); err != nil {
			return nil, err
		}
		return number, nil
	}
	if base == "BOOLEAN" {
		switch strings.ToLower(text) {
		case "true":
			return true, nil
		case "false":
			return false, nil
		default:
			return nil, errors.New("invalid Boolean cell")
		}
	}
	return text, nil
}

func nativeImportTypeSupported(engine string, field column) bool {
	base := jsonlSQLType(engine, field)
	if jsonlBinaryField(base) || jsonlIntegerBits(base) != 0 || jsonlFloatBits(base) != 0 {
		return true
	}
	switch base {
	case "NUMERIC", "DECIMAL", "BOOLEAN", "TEXT", "VARCHAR", "CHAR", "CHARACTER", "CHARACTER VARYING",
		"TINYTEXT", "MEDIUMTEXT", "LONGTEXT", "JSON", "JSONB", "DATE", "DATETIME", "TIMESTAMP",
		"TIMESTAMP WITH TIME ZONE", "TIMESTAMP WITHOUT TIME ZONE", "UUID":
		return true
	default:
		return false
	}
}

func validateNativeImportScalar(engine string, field column, item any) error {
	text, stringValue := item.(string)
	if !stringValue {
		if blob, binaryValue := item.([]byte); binaryValue && engine == "mysql" {
			base := jsonlSQLType(engine, field)
			binaryOverflow := false
			switch base {
			case "TINYBLOB":
				binaryOverflow = len(blob) > 255
			case "BLOB":
				binaryOverflow = len(blob) > 65535
			case "MEDIUMBLOB":
				binaryOverflow = len(blob) > (1<<24)-1
			case "VARBINARY":
				limit, ok := jsonlTypeIntArgument(field.Type)
				binaryOverflow = !ok || int64(len(blob)) > limit
			}
			if binaryOverflow {
				return errors.New("binary cell exceeds the destination field")
			}
		}
		return nil
	}
	base := jsonlSQLType(engine, field)
	if !utf8.ValidString(text) || strings.ContainsRune(text, 0) {
		return errors.New("invalid text cell")
	}
	switch base {
	case "VARCHAR", "CHAR", "CHARACTER", "CHARACTER VARYING":
		if limit, ok := jsonlTypeIntArgument(field.Type); ok && int64(utf8.RuneCountInString(text)) > limit {
			return errors.New("text cell exceeds the declared length")
		}
	case "TINYTEXT", "TEXT", "MEDIUMTEXT":
		if engine == "mysql" {
			maximum := map[string]int{"TINYTEXT": 255, "TEXT": 65535, "MEDIUMTEXT": (1 << 24) - 1}[base]
			if len(text) > maximum {
				return errors.New("text cell exceeds the destination field")
			}
		}
	case "JSON", "JSONB":
		if !json.Valid([]byte(text)) || !validJSONLSurrogates([]byte(text)) {
			return errors.New("invalid SQL JSON document")
		}
	case "DATE":
		if _, err := time.Parse(time.DateOnly, text); err != nil || strings.HasPrefix(text, "0000") {
			return errors.New("date must use ISO year-month-day")
		}
	case "DATETIME", "TIMESTAMP", "TIMESTAMP WITH TIME ZONE", "TIMESTAMP WITHOUT TIME ZONE":
		valid := false
		layouts := []string{time.DateTime, "2006-01-02T15:04:05"}
		if base == "TIMESTAMP WITH TIME ZONE" {
			layouts = []string{time.RFC3339Nano, "2006-01-02 15:04:05Z07:00"}
		}
		for _, layout := range layouts {
			if _, err := time.Parse(layout, text); err == nil && !strings.HasPrefix(text, "0000") {
				valid = true
				break
			}
		}
		if !valid {
			return errors.New("invalid ISO timestamp")
		}
		precision := int64(6)
		if engine == "mysql" {
			precision = 0
		}
		if declared, ok := jsonlTypeIntArgument(field.Type); ok {
			precision = declared
		}
		if _, fraction, ok := strings.Cut(text, "."); ok {
			if end := strings.IndexFunc(fraction, func(r rune) bool { return r < '0' || r > '9' }); end >= 0 {
				fraction = fraction[:end]
			}
			if int64(len(strings.TrimRight(fraction, "0"))) > precision {
				return errors.New("the timestamp exceeds the declared fractional precision")
			}
		}
	case "UUID":
		if len(text) != 36 || text[8] != '-' || text[13] != '-' || text[18] != '-' || text[23] != '-' {
			return errors.New("invalid UUID length")
		}
		for i, char := range text {
			if i == 8 || i == 13 || i == 18 || i == 23 {
				continue
			}
			if !(char >= '0' && char <= '9' || char >= 'a' && char <= 'f' || char >= 'A' && char <= 'F') {
				return errors.New("invalid UUID digit")
			}
		}
	}
	return nil
}

func nativeImportSampleCell(item any) value {
	switch item := item.(type) {
	case json.Number:
		cell := boundedText(string(item))
		if cell.Kind == "text" {
			cell.Kind = "number"
		}
		return cell
	case bool:
		if item {
			return value{Kind: "boolean", Text: "true"}
		}
		return value{Kind: "boolean", Text: "false"}
	default:
		return jsonlImportPreview(item)
	}
}
