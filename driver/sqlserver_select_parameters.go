package main

import (
	"bytes"
	"encoding/json"
	"io"
	"slices"
	"unicode/utf8"
)

func prepareSQLServerSelect(statement string, values map[string]queryParameter) (sqlServerSelect, []string, error) {
	plan, err := parseSQLServerSelect(statement)
	if err != nil {
		return sqlServerSelect{}, nil, err
	}
	required, sites := sqlServerParameterSites(&plan)
	if len(required) > maxQueryParameterNames || len(sites) > maxQueryParameterOccurrences {
		return sqlServerSelect{}, nil, errSQLServerUnsupportedSelect
	}
	if values == nil && len(required) != 0 {
		return sqlServerSelect{}, required, nil
	}
	parsed, ok := parseNativeScriptParameters(required, values)
	if !ok || values != nil && len(required) == 0 {
		return sqlServerSelect{}, nil, errSQLServerUnsupportedSelect
	}
	for _, site := range sites {
		value := parsed[site.name]
		if value == nil {
			value = sqlServerSelectBoundNull{}
		}
		if !site.accepts(value) {
			return sqlServerSelect{}, nil, errSQLServerUnsupportedSelect
		}
		*site.operand = value
	}
	return plan, nil, nil
}

type sqlServerParameterSite struct {
	name    string
	operand *any
	accepts func(any) bool
}

func sqlServerParameterSites(plan *sqlServerSelect) ([]string, []sqlServerParameterSite) {
	var required []string
	var sites []sqlServerParameterSite
	appendSite := func(operand *any, accepts func(any) bool) {
		name, parameter := (*operand).(sqlServerSelectParameter)
		if !parameter {
			return
		}
		if !slices.Contains(required, string(name)) {
			required = append(required, string(name))
		}
		sites = append(sites, sqlServerParameterSite{string(name), operand, accepts})
	}
	for i := range plan.filters {
		filter := &plan.filters[i]
		var operands []any
		switch value := filter.value.(type) {
		case sqlServerSelectList:
			operands = value
		case *sqlServerSelectRange:
			operands = value[:]
		default:
			appendSite(&filter.value, filter.operator.acceptsValue)
		}
		for i := range operands {
			appendSite(&operands[i], filter.operator.acceptsValue)
		}
	}
	if plan.page != nil {
		appendSite(&plan.page.offset, func(value any) bool {
			_, valid := sqlServerPageCount(value, 0)
			return valid
		})
		appendSite(&plan.page.fetch, func(value any) bool {
			_, valid := sqlServerPageCount(value, 1)
			return valid
		})
	}
	return required, sites
}

func decodeQueryRequest(input io.Reader, byteLimit int, req *request) error {
	limited := &io.LimitedReader{R: input, N: int64(byteLimit)}
	decoder := json.NewDecoder(limited)
	var raw json.RawMessage
	if err := decoder.Decode(&raw); err != nil {
		return err
	}
	// Keep legacy decoding, including its single-document streaming contract,
	// for the existing engines. The native SQL Server query accepts only its
	// own strict request shape.
	legacy := json.NewDecoder(bytes.NewReader(raw))
	legacy.DisallowUnknownFields()
	if err := legacy.Decode(req); err != nil || req.Source.Engine != "sqlserver" {
		return err
	}
	tail, err := io.ReadAll(io.MultiReader(decoder.Buffered(), io.LimitReader(input, limited.N+1)))
	if err != nil {
		return err
	}
	if decoder.InputOffset()+int64(len(tail)) > int64(byteLimit) || len(bytes.Trim(tail, " \r\n\t")) != 0 ||
		!utf8.Valid(raw) || !validJSONLSurrogates(raw) {
		return errSQLServerRequest
	}
	*req = request{}
	return decodeUniqueJSONObject(raw, func(key string, decoder *json.Decoder) error {
		switch key {
		case "operation":
			return decodeRestoreValue(decoder, &req.Operation)
		case "source":
			return decodeRestoreSource(decoder, &req.Source)
		case "sql":
			return decodeRestoreValue(decoder, &req.SQL)
		case "parameters":
			var raw json.RawMessage
			if err := decoder.Decode(&raw); err != nil {
				return err
			}
			values, err := decodeNativeQueryParameters(raw)
			req.Parameters = values
			return err
		default:
			return errSQLServerRequest
		}
	})
}
