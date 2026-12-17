package main

import (
	"bytes"
	"context"
	"crypto/sha256"
	"database/sql"
	"encoding/base64"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"math"
	"regexp"
	"strconv"
	"strings"
	"unicode/utf8"
)

func readJSONLImport(ctx context.Context, db queryer, req request, tx *sql.Tx) (*transferResult, error) {
	path, err := workspaceOutputPath(req.Transfer.Path, ".jsonl")
	if err != nil {
		return nil, err
	}
	file, err := openImportFile(path, "JSON Lines")
	if err != nil {
		return nil, err
	}
	defer file.Close()
	// Keep private immutable bytes so reviewed content cannot be swapped
	// between validation and writes, including by editing the open inode.
	data, err := io.ReadAll(io.LimitReader(jsonlInputReader{ctx, file}, transferMaxBytes+1))
	if err != nil {
		return nil, err
	}
	if len(data) > transferMaxBytes {
		return nil, errors.New("The JSON Lines input exceeds the 128 MiB transfer limit.")
	}
	if !utf8.Valid(data) {
		return nil, errors.New("The JSON Lines file must contain valid UTF-8.")
	}
	engine := req.Source.Engine
	columns, err := listColumns(ctx, db, engine, req.Object)
	if err != nil {
		return nil, err
	}
	digest, err := jsonlImportDigest(req, data, columns)
	if err != nil {
		return nil, err
	}
	if tx != nil && digest != req.Transfer.ReviewedDigest {
		return nil, errors.New("The JSON Lines file or destination schema changed after review. No rows were imported.")
	}

	result := &transferResult{Digest: digest}
	binding := jsonlImportBinding{engine: engine, columns: columns}
	// Validate every row before executing INSERTs, even for malformed files
	// supplied with a matching digest by a client outside the review UI.
	if err := walkJSONLObjects(ctx, data, func(index int, record jsonlImportRecord) error {
		if index == 0 {
			if err := binding.resolve(record.keys); err != nil {
				return err
			}
			result.Fields = record.keys
			if tx == nil {
				visible := min(20, len(result.Fields))
				result.Preview = &grid{Columns: result.Fields[:visible], Rows: [][]value{}, HiddenColumns: len(result.Fields) - visible}
			}
		}
		if err := binding.bind(record); err != nil {
			return err
		}
		if result.Preview != nil && index < 20 {
			cells := make([]value, len(result.Preview.Columns))
			for i, name := range result.Preview.Columns {
				cells[i] = jsonlImportPreview(record.fields[name])
			}
			result.Preview.Rows = append(result.Preview.Rows, cells)
		}
		result.Rows++
		return nil
	}); err != nil {
		return nil, err
	}
	if result.Preview != nil {
		result.Preview.MoreRows = result.Rows > len(result.Preview.Rows)
	}
	if tx == nil {
		return result, nil
	}
	if err := enforceDatabaseWritePolicy(req); err != nil {
		return nil, err
	}
	insert, err := tx.PrepareContext(ctx, csvInsertSQL(engine, req.Object, binding.fields))
	if err != nil {
		return nil, err
	}
	defer insert.Close()
	if err := walkJSONLObjects(ctx, data, func(_ int, record jsonlImportRecord) error {
		if err := binding.bind(record); err != nil {
			return err
		}
		if _, err := insert.ExecContext(ctx, binding.args...); err != nil {
			return fmt.Errorf("insert failed: %w", err)
		}
		if engine == "mysql" {
			warned, err := mysqlWriteWarned(ctx, tx)
			if err != nil {
				return err
			}
			if warned {
				return errors.New("MySQL reported a warning while converting the values. No rows were imported.")
			}
		}
		return nil
	}); err != nil {
		return nil, err
	}
	return result, nil
}

type jsonlInputReader struct {
	ctx context.Context
	io.Reader
}

func (r jsonlInputReader) Read(data []byte) (int, error) {
	if err := r.ctx.Err(); err != nil {
		return 0, err
	}
	return r.Reader.Read(data)
}

func jsonlImportDigest(req request, data []byte, columns []column) (string, error) {
	target := req.Source.withoutCredentials()
	metadata, err := json.Marshal(struct {
		Target  source
		Object  object
		Columns []column
	}{target, req.Object, columns})
	if err != nil {
		return "", err
	}
	digest := sha256.New()
	_, _ = digest.Write([]byte("codeyard-jsonl-import-v1\x00"))
	_, _ = digest.Write(data)
	_, _ = digest.Write([]byte{0})
	_, _ = digest.Write(metadata)
	return hex.EncodeToString(digest.Sum(nil)), nil
}

type jsonlImportRecord struct {
	keys   []string
	fields map[string]any
}

func walkJSONLObjects(ctx context.Context, data []byte, visit func(int, jsonlImportRecord) error) error {
	if len(data) == 0 {
		return errors.New("The JSON Lines file contains no data rows.")
	}
	for index := 0; len(data) != 0; index++ {
		if err := ctx.Err(); err != nil {
			return err
		}
		if index == transferMaxRows {
			return errors.New("The file exceeds the 100,000-row JSON Lines transfer limit.")
		}
		line, rest, _ := bytes.Cut(data, []byte{'\n'})
		record, err := parseJSONLImportRecord(line)
		if err == nil {
			err = visit(index, record)
		}
		if err != nil {
			return fmt.Errorf("JSON Lines data row %d: %w", index+1, err)
		}
		data = rest
	}
	return nil
}

func parseJSONLImportRecord(line []byte) (jsonlImportRecord, error) {
	if !validJSONLSurrogates(line) {
		return jsonlImportRecord{}, errors.New("JSON strings must use valid Unicode escapes.")
	}
	decoder := json.NewDecoder(bytes.NewReader(line))
	decoder.UseNumber()
	if start, err := decoder.Token(); err != nil || start != json.Delim('{') {
		return jsonlImportRecord{}, errors.New("each line must contain one JSON object.")
	}
	record := jsonlImportRecord{fields: make(map[string]any)}
	for decoder.More() {
		if len(record.keys) == transferMaxFields {
			return jsonlImportRecord{}, errors.New("a JSON object can contain up to 512 fields.")
		}
		token, err := decoder.Token()
		name, ok := token.(string)
		if err != nil || !ok {
			return jsonlImportRecord{}, errors.New("invalid JSON object field name.")
		}
		if _, duplicate := record.fields[name]; duplicate {
			return jsonlImportRecord{}, fmt.Errorf("duplicate field %q.", name)
		}
		item, err := decodeJSONLImportCell(decoder)
		if err != nil {
			return jsonlImportRecord{}, fmt.Errorf("field %q: %w", name, err)
		}
		record.keys = append(record.keys, name)
		record.fields[name] = item
	}
	if end, err := decoder.Token(); err != nil || end != json.Delim('}') {
		return jsonlImportRecord{}, errors.New("invalid JSON object.")
	}
	if _, err := decoder.Token(); !errors.Is(err, io.EOF) {
		return jsonlImportRecord{}, errors.New("each line must contain one JSON object.")
	}
	if len(record.keys) == 0 {
		return jsonlImportRecord{}, errors.New("a JSON object must supply at least one field.")
	}
	return record, nil
}

func decodeJSONLImportCell(decoder *json.Decoder) (any, error) {
	token, err := decoder.Token()
	if err != nil {
		return nil, errors.New("invalid JSON value.")
	}
	switch token {
	case json.Delim('{'):
		key, err := decoder.Token()
		if err != nil || key != "$binary" {
			return nil, errors.New("nested objects must use the $binary tag.")
		}
		value, err := decoder.Token()
		text, ok := value.(string)
		if err != nil || !ok || strings.ContainsAny(text, "\r\n") {
			return nil, errors.New("the $binary tag requires standard base64 text.")
		}
		end, err := decoder.Token()
		if err != nil || end != json.Delim('}') {
			return nil, errors.New("the $binary tag must be the object's only field.")
		}
		data, err := base64.StdEncoding.Strict().DecodeString(text)
		if err != nil {
			return nil, errors.New("the $binary tag requires standard base64 text.")
		}
		return data, nil
	case json.Delim('['):
		return nil, errors.New("arrays are unavailable in JSON Lines imports.")
	default:
		return token, nil
	}
}

// encoding/json replaces unpaired UTF-16 escapes with U+FFFD. Validate
// surrogate pairing first so escaped names and text remain exact.
func validJSONLSurrogates(line []byte) bool {
	for {
		index := bytes.IndexByte(line, '\\')
		if index < 0 || index+1 == len(line) {
			return true
		}
		line = line[index+1:]
		if len(line) < 5 || line[0] != 'u' {
			line = line[1:]
			continue
		}
		code, err := strconv.ParseUint(string(line[1:5]), 16, 16)
		line = line[5:]
		if err != nil || code < 0xd800 || code > 0xdfff {
			continue
		}
		if code >= 0xdc00 || !bytes.HasPrefix(line, []byte{'\\', 'u'}) || len(line) < 6 {
			return false
		}
		low, err := strconv.ParseUint(string(line[2:6]), 16, 16)
		if err != nil || low < 0xdc00 || low > 0xdfff {
			return false
		}
		line = line[6:]
	}
}

type jsonlImportBinding struct {
	engine  string
	columns []column
	fields  []column
	args    []any
}

func (binding *jsonlImportBinding) resolve(keys []string) error {
	known := make(map[string]column, len(binding.columns))
	for _, field := range binding.columns {
		if !utf8.ValidString(field.Name) || !utf8.ValidString(field.Type) || !utf8.ValidString(field.ComparisonType) ||
			!utf8.ValidString(field.Default.String) {
			return errors.New("the destination contains invalid UTF-8 column metadata.")
		}
		if _, duplicate := known[field.Name]; duplicate {
			return errors.New("the destination returned ambiguous column metadata.")
		}
		known[field.Name] = field
	}
	for _, name := range keys {
		field, exists := known[name]
		if !exists || field.Generated {
			return fmt.Errorf("column %q is missing or generated.", name)
		}
		binding.fields = append(binding.fields, field)
		delete(known, name)
	}
	for _, field := range binding.columns {
		if _, missing := known[field.Name]; missing && !field.Generated && field.Nullable == "No" && !field.Default.Valid && field.Primary == 0 {
			return fmt.Errorf("required column %q is missing.", field.Name)
		}
	}
	binding.args = make([]any, len(binding.fields))
	return nil
}

func (binding *jsonlImportBinding) bind(record jsonlImportRecord) error {
	if len(record.fields) != len(binding.fields) {
		return errors.New("every row must contain the same set of fields as the first row.")
	}
	for index, field := range binding.fields {
		item, present := record.fields[field.Name]
		if !present {
			return errors.New("every row must contain the same set of fields as the first row.")
		}
		value, err := bindJSONLImportValue(binding.engine, field, item)
		if err != nil {
			return fmt.Errorf("column %q: %w", field.Name, err)
		}
		binding.args[index] = value
	}
	return nil
}

func jsonlImportPreview(item any) value {
	switch item := item.(type) {
	case []byte:
		return formatValue(item, "BLOB")
	case json.Number:
		return boundedText(string(item))
	default:
		return formatValue(item, "")
	}
}

var sqliteNumberText = regexp.MustCompile(`^[+-]?(?:[0-9]+(?:\.[0-9]*)?|\.[0-9]+)(?:[eE][+-]?[0-9]+)?$`)

func bindJSONLImportValue(engine string, field column, item any) (any, error) {
	base := jsonlSQLType(engine, field)
	switch value := item.(type) {
	case nil:
		if field.Nullable == "No" {
			return nil, errors.New("NULL is unavailable for this required field.")
		}
		return nil, nil
	case string:
		if engine == "postgres" && strings.ContainsRune(value, 0) {
			return nil, errors.New("PostgreSQL text cannot contain NUL characters.")
		}
		if engine == "sqlite" {
			if (base == "INTEGER" || base == "REAL" || base == "NUMERIC") &&
				sqliteNumberText.MatchString(strings.Trim(value, " \t\r\n\v\f")) {
				return nil, errors.New("the SQLite destination would convert this text to a number.")
			}
		} else if jsonlIntegerBits(base) != 0 || jsonlFloatBits(base) != 0 || base == "NUMERIC" || base == "DECIMAL" ||
			base == "BOOLEAN" || jsonlBinaryField(base) {
			return nil, errors.New("this field requires a native number, Boolean, or binary tag.")
		}
		return value, nil
	case bool:
		switch engine {
		case "sqlite":
			if base != "TEXT" && base != "REAL" {
				return value, nil
			}
		case "postgres":
			if base == "BOOLEAN" {
				return strconv.FormatBool(value), nil
			}
		case "mysql":
			if base == "TINYINT" || base == "BOOLEAN" {
				return value, nil
			}
		}
		return nil, errors.New("this destination cannot accept a Boolean without coercion.")
	case []byte:
		switch {
		case engine == "sqlite":
			return value, nil
		case engine == "postgres" && base == "BYTEA":
			return "\\x" + hex.EncodeToString(value), nil
		case engine == "mysql" && jsonlBinaryField(base):
			if base == "BINARY" {
				length, valid := jsonlTypeIntArgument(field.Type)
				if !valid || int64(len(value)) != length {
					return nil, errors.New("the binary value does not match the fixed field width.")
				}
			}
			return value, nil
		}
		return nil, errors.New("this destination field does not accept a binary tag.")
	case json.Number:
		return bindJSONLImportNumber(engine, base, field.Type, string(value))
	default:
		return nil, errors.New("invalid JSON value type.")
	}
}

func jsonlSQLType(engine string, field column) string {
	name := strings.ToUpper(field.Type)
	if engine == "sqlite" {
		switch {
		case strings.Contains(name, "INT"):
			return "INTEGER"
		case strings.Contains(name, "CHAR") || strings.Contains(name, "CLOB") || strings.Contains(name, "TEXT"):
			return "TEXT"
		case name == "" || strings.Contains(name, "BLOB"):
			return "BLOB"
		case strings.Contains(name, "REAL") || strings.Contains(name, "FLOA") || strings.Contains(name, "DOUB"):
			return "REAL"
		default:
			return "NUMERIC"
		}
	}
	if engine == "postgres" && field.ComparisonType != "" {
		return strings.ToUpper(field.ComparisonType)
	}
	name, _, _ = strings.Cut(name, "(")
	if engine == "mysql" {
		name, _, _ = strings.Cut(name, " ")
	}
	return strings.TrimSpace(name)
}

func jsonlBinaryField(base string) bool {
	switch base {
	case "BYTEA", "BINARY", "VARBINARY", "BLOB", "TINYBLOB", "MEDIUMBLOB", "LONGBLOB":
		return true
	}
	return false
}

func jsonlIntegerBits(base string) int {
	switch base {
	case "TINYINT":
		return 8
	case "SMALLINT":
		return 16
	case "MEDIUMINT":
		return 24
	case "INTEGER", "INT":
		return 32
	case "BIGINT":
		return 64
	}
	return 0
}

func jsonlFloatBits(base string) int {
	switch base {
	case "REAL", "FLOAT":
		return 32
	case "DOUBLE", "DOUBLE PRECISION":
		return 64
	}
	return 0
}

type jsonlNumberShape struct {
	digits   string
	exponent int64 // power of ten after removal of the decimal point
	negative bool
}

func jsonlDecimalShape(input string) (jsonlNumberShape, error) {
	// PostgreSQL NUMERIC can expose 131072 integral and 16383 fractional digits.
	if len(input) > 150_000 {
		return jsonlNumberShape{}, errors.New("the number exceeds the supported decimal length.")
	}
	var shape jsonlNumberShape
	input, shape.negative = strings.CutPrefix(input, "-")
	if index := strings.IndexAny(input, "eE"); index >= 0 {
		var err error
		shape.exponent, err = strconv.ParseInt(input[index+1:], 10, 32)
		if err != nil {
			return jsonlNumberShape{}, errors.New("the number has an unsupported exponent.")
		}
		input = input[:index]
	}
	whole, fraction, _ := strings.Cut(input, ".")
	digits := strings.TrimLeft(whole+fraction, "0")
	if digits == "" {
		return jsonlNumberShape{digits: "0"}, nil
	}
	shape.digits = strings.TrimRight(digits, "0")
	shape.exponent += int64(len(digits) - len(shape.digits) - len(fraction))
	return shape, nil
}

func (n jsonlNumberShape) integerText(bits int, unsigned bool) (string, error) {
	outOfRange := errors.New("the number does not fit the destination integer range.")
	if n.exponent < 0 || int64(len(n.digits))+n.exponent > 20 {
		return "", outOfRange
	}
	text := n.digits + strings.Repeat("0", int(n.exponent))
	if n.negative {
		text = "-" + text
	}
	if unsigned {
		if _, err := strconv.ParseUint(text, 10, bits); err != nil {
			return "", outOfRange
		}
	} else if _, err := strconv.ParseInt(text, 10, bits); err != nil {
		return "", outOfRange
	}
	return text, nil
}

func (n jsonlNumberShape) floatValue(input string, bits int) (float64, error) {
	value, err := strconv.ParseFloat(input, bits)
	if err == nil && !math.IsInf(value, 0) && !math.IsNaN(value) {
		// Text exports may encode a Float32 converted to float64 by the driver.
		for _, width := range []int{bits, 64} {
			rendered := strconv.FormatFloat(value, 'g', -1, width)
			if shape, err := jsonlDecimalShape(rendered); err == nil && shape == n {
				return value, nil
			}
		}
	}
	return 0, errors.New("the number would lose precision in the destination floating-point field.")
}

func bindJSONLImportNumber(engine, base, declared, input string) (any, error) {
	shape, err := jsonlDecimalShape(input)
	if err != nil {
		return nil, err
	}
	if engine == "sqlite" {
		if base == "TEXT" {
			return nil, errors.New("the SQLite destination would convert this number to text.")
		}
		if base != "REAL" && shape.exponent >= 0 {
			integer, err := shape.integerText(64, false)
			if err != nil {
				return nil, err
			}
			return strconv.ParseInt(integer, 10, 64)
		}
		return shape.floatValue(input, 64)
	}
	if bits := jsonlIntegerBits(base); bits != 0 {
		return shape.integerText(bits, strings.Contains(strings.ToUpper(declared), "UNSIGNED"))
	}
	if bits := jsonlFloatBits(base); bits != 0 {
		if _, err := shape.floatValue(input, bits); err != nil {
			return nil, err
		}
		return input, nil
	}
	if base == "DECIMAL" || base == "NUMERIC" {
		if shape.negative && strings.Contains(strings.ToUpper(declared), "UNSIGNED") {
			return nil, errors.New("the number does not fit the destination unsigned decimal.")
		}
		if err := jsonlCheckDecimalScale(declared, shape); err != nil {
			return nil, err
		}
		return input, nil
	}
	return nil, errors.New("this destination field does not accept a number.")
}

func jsonlCheckDecimalScale(declared string, shape jsonlNumberShape) error {
	if shape.digits == "0" {
		return nil
	}
	_, arguments, hasTypmod := strings.Cut(declared, "(")
	if !hasTypmod {
		return nil
	}
	arguments, _, _ = strings.Cut(arguments, ")")
	precisionText, scaleText, hasScale := strings.Cut(arguments, ",")
	precision, precisionErr := strconv.ParseInt(strings.TrimSpace(precisionText), 10, 32)
	var scale int64
	var scaleErr error
	if hasScale {
		scale, scaleErr = strconv.ParseInt(strings.TrimSpace(scaleText), 10, 32)
	}
	if precisionErr != nil || scaleErr != nil || precision <= 0 {
		return errors.New("the destination decimal precision could not be verified.")
	}
	if shape.exponent < -scale || shape.exponent+int64(len(shape.digits)) > precision-scale {
		return errors.New("the number does not fit the destination decimal precision and scale.")
	}
	return nil
}

func jsonlTypeIntArgument(declared string) (int64, bool) {
	_, args, ok := strings.Cut(declared, "(")
	if !ok {
		return 0, false
	}
	value, _, _ := strings.Cut(args, ")")
	n, err := strconv.ParseInt(strings.TrimSpace(value), 10, 32)
	return n, err == nil && n > 0
}
