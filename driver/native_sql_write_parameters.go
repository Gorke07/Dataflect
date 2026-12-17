package main

import (
	"encoding/json"
	"errors"
	"io"
	"slices"
	"strconv"
	"strings"
)

var errInvalidNativeSQLWriteParameters = errors.New("invalid reviewed SQL parameters")

type nativeSQLWriteParameterInput struct {
	values map[string]queryParameter
}

func (input *nativeSQLWriteParameterInput) UnmarshalJSON(data []byte) error {
	if input.values != nil {
		return errInvalidNativeSQLWriteParameters
	}
	values, err := decodeNativeQueryParameters(data)
	if err != nil {
		return errInvalidNativeSQLWriteParameters
	}
	input.values = values
	return nil
}

func decodeNativeSQLWriteRequest(input io.Reader, byteLimit int, req *request) error {
	reader, err := strictFileExportRequest(input, byteLimit)
	if err != nil {
		return err
	}
	// The explicit field shadows the general request's parameter map, so
	// null values and duplicate or unknown keys fail before execution.
	type commonRequest request
	wire := struct {
		*commonRequest
		Parameters nativeSQLWriteParameterInput `json:"parameters"`
	}{commonRequest: (*commonRequest)(req)}
	decoder := json.NewDecoder(reader)
	decoder.DisallowUnknownFields()
	if err := decoder.Decode(&wire); err != nil {
		return err
	}
	req.Parameters = wire.Parameters.values
	return nil
}

type nativeSQLWriteBoundScalar struct {
	value any
}

func (statement nativeSQLWriteStatement) parameterNames() []string {
	var names []string
	for _, fields := range [][]nativeSQLWriteField{statement.assignments, statement.predicates} {
		for _, field := range fields {
			if name, ok := field.raw.(nativeSQLWriteParameterName); ok && !slices.Contains(names, string(name)) {
				names = append(names, string(name))
			}
		}
	}
	return names
}

func (statement *nativeSQLWriteStatement) bindParameters(names []string, values map[string]queryParameter) bool {
	if len(names) != len(values) {
		return false
	}
	if len(names) == 0 {
		return true
	}
	bound := make(map[nativeSQLWriteParameterName]any, len(names))
	totalBytes := 0
	for _, name := range names {
		parameter, ok := values[name]
		totalBytes += len(parameter.Text)
		if !ok || totalBytes > maxQueryParameterTotalBytes {
			return false
		}
		value, err := parseQueryParameter(name, parameter)
		if err != nil {
			return false
		}
		// Use the same exact-number representation as SQL write literals.
		// Passing a real through float64 here could round a DECIMAL value
		// before the target-column binder checks its scale and precision.
		switch typed := value.(type) {
		case int64:
			value = json.Number(strconv.FormatInt(typed, 10))
		case float64:
			value = nativeSQLWriteRealNumber(parameter.Text)
		}
		bound[nativeSQLWriteParameterName(name)] = value
	}
	return bindNativeSQLWriteFields(statement.assignments, bound, false) &&
		bindNativeSQLWriteFields(statement.predicates, bound, true)
}

func bindNativeSQLWriteFields(fields []nativeSQLWriteField, values map[nativeSQLWriteParameterName]any, predicate bool) bool {
	for index := range fields {
		if name, isParameter := fields[index].raw.(nativeSQLWriteParameterName); isParameter {
			value := values[name]
			if predicate && value == nil {
				// Equality with NULL remains outside this grammar.
				return false
			}
			fields[index].raw = nativeSQLWriteBoundScalar{value: value}
		}
	}
	return true
}

// The shared parser has already validated this finite decimal. Make forms
// such as +.5 and 001. valid JSON numbers without changing their exact value.
func nativeSQLWriteRealNumber(input string) json.Number {
	input, negative := strings.CutPrefix(input, "-")
	input = strings.TrimPrefix(input, "+")
	var exponent string
	if at := strings.IndexAny(input, "eE"); at >= 0 {
		input, exponent = input[:at], input[at:]
	}
	whole, fraction, _ := strings.Cut(input, ".")
	whole = strings.TrimLeft(whole, "0")
	if whole == "" {
		whole = "0"
	}
	if negative {
		whole = "-" + whole
	}
	if fraction != "" {
		whole += "." + fraction
	}
	return json.Number(whole + exponent)
}

type nativeSQLWriteDigestV1 struct {
	Version                            int
	SQL, Environment, Identity, Layout string
	Preimages                          []string
}

func nativeSQLWriteDigest(req request, identity, layout string, preimages []string) (string, error) {
	base := nativeSQLWriteDigestV1{1, req.SQL, req.NativeSQLWrite.Environment, identity, layout, preimages}
	if len(req.Parameters) == 0 {
		return migrationHash(base)
	}
	base.Version = 2
	// JSON encodes the map in a stable key order and includes each validated
	// kind and exact value without exposing either in the returned receipt.
	return migrationHash(struct {
		nativeSQLWriteDigestV1
		Parameters map[string]queryParameter
	}{base, req.Parameters})
}
