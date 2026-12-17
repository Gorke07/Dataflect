package main

import (
	"bytes"
	"encoding/json"
	"errors"
	"io"
	"net/netip"
	"strings"
	"unicode"
	"unicode/utf16"
	"unicode/utf8"
)

const databasePolicyMaxEndpoints = 64

type databasePolicyEndpoint struct {
	engine   string
	host     string
	port     uint16
	database string
	ssh      string
}

func decodeDatabasePolicy(data []byte) (databasePolicy, error) {
	if len(data) > databasePolicyLimit || !utf8.Valid(data) || !validJSONLSurrogates(data) {
		return databasePolicy{}, errDatabasePolicyDenied
	}
	var (
		version      int
		writes       []string
		endpoints    []json.RawMessage
		hasEndpoints bool
	)
	if err := parseDatabasePolicyObject(data, func(key string, decoder *json.Decoder) error {
		switch key {
		case "version":
			return decoder.Decode(&version)
		case "allowed_write_environments":
			return decoder.Decode(&writes)
		case "endpoints":
			hasEndpoints = true
			return decoder.Decode(&endpoints)
		default:
			return errDatabasePolicyDenied
		}
	}); err != nil {
		return databasePolicy{}, err
	}
	if writes == nil || len(writes) > 2 || version != 1 && version != 2 ||
		version == 1 && hasEndpoints || version == 2 && (endpoints == nil || len(endpoints) > databasePolicyMaxEndpoints) {
		return databasePolicy{}, errDatabasePolicyDenied
	}
	policy := databasePolicy{managed: true}
	for _, environment := range writes {
		bit := databaseWriteBit(environment)
		if bit == 0 || policy.writes&bit != 0 {
			return databasePolicy{}, errDatabasePolicyDenied
		}
		policy.writes |= bit
	}
	if version == 2 {
		rules := make(map[databasePolicyEndpoint]string, len(endpoints))
		for _, endpoint := range endpoints {
			identity, environment, err := decodeDatabasePolicyEndpoint(endpoint)
			if err != nil || rules[identity] != "" {
				return databasePolicy{}, errDatabasePolicyDenied
			}
			rules[identity] = environment
		}
		policy.classifiers = []map[databasePolicyEndpoint]string{rules}
	}
	return policy, nil
}

func parseDatabasePolicyObject(data []byte, field func(key string, decoder *json.Decoder) error) error {
	if err := decodeUniqueJSONObject(data, field); err != nil {
		return errDatabasePolicyDenied
	}
	return nil
}

func decodeUniqueJSONObject(data []byte, field func(key string, decoder *json.Decoder) error) error {
	invalid := errors.New("Invalid JSON object.")
	decoder := json.NewDecoder(bytes.NewReader(data))
	if token, err := decoder.Token(); err != nil || token != json.Delim('{') {
		return invalid
	}
	seen := make(map[string]bool)
	for decoder.More() {
		token, err := decoder.Token()
		key, ok := token.(string)
		if err != nil || !ok || seen[key] || field(key, decoder) != nil {
			return invalid
		}
		seen[key] = true
	}
	if end, err := decoder.Token(); err != nil || end != json.Delim('}') {
		return invalid
	}
	if _, err := decoder.Token(); err != io.EOF {
		return invalid
	}
	return nil
}

func decodeDatabasePolicyEndpoint(data []byte) (databasePolicyEndpoint, string, error) {
	var engine, host, database, route, environment string
	var port uint16
	if err := parseDatabasePolicyObject(data, func(key string, decoder *json.Decoder) error {
		switch key {
		case "engine":
			return decoder.Decode(&engine)
		case "host":
			return decoder.Decode(&host)
		case "port":
			return decoder.Decode(&port)
		case "database":
			return decoder.Decode(&database)
		case "ssh_bastion":
			if err := decoder.Decode(&route); err != nil || !validSSHBastionAlias(route) {
				return errDatabasePolicyDenied
			}
			return nil
		case "environment":
			return decoder.Decode(&environment)
		default:
			return errDatabasePolicyDenied
		}
	}); err != nil {
		return databasePolicyEndpoint{}, "", err
	}
	identity, valid := policyEndpointIdentity(engine, host, port, database, route)
	switch environment {
	case "development", "staging", "production", "unclassified":
	default:
		valid = false
	}
	if !valid {
		return databasePolicyEndpoint{}, "", errDatabasePolicyDenied
	}
	return identity, environment, nil
}

func policyEndpointIdentity(engine, host string, port uint16, database, route string) (databasePolicyEndpoint, bool) {
	host, valid := normalizedDatabasePolicyHost(host)
	if !valid || port == 0 || engine != "postgres" && engine != "mysql" && engine != "sqlserver" ||
		strings.TrimSpace(database) == "" || utf8.RuneCountInString(database) > 256 ||
		!utf8.ValidString(database) || strings.ContainsFunc(database, unsafeDatabasePolicyCharacter) ||
		route != "" && !validSSHBastionAlias(route) ||
		engine == "sqlserver" && (route != "" || len(utf16.Encode([]rune(database))) > 128) {
		return databasePolicyEndpoint{}, false
	}
	return databasePolicyEndpoint{engine, host, port, database, route}, true
}

func normalizedDatabasePolicyHost(host string) (string, bool) {
	if addr, err := netip.ParseAddr(host); err == nil && addr.Zone() == "" {
		return addr.Unmap().String(), true
	}
	if len(host) == 0 || len(host) > 253 {
		return "", false
	}
	for label := range strings.SplitSeq(strings.TrimSuffix(host, "."), ".") {
		if len(label) == 0 || len(label) > 63 || label[0] == '-' || label[len(label)-1] == '-' {
			return "", false
		}
		for i := range len(label) {
			c := label[i]
			if !(c >= 'a' && c <= 'z' || c >= 'A' && c <= 'Z' || c >= '0' && c <= '9' || c == '-') {
				return "", false
			}
		}
	}
	return strings.ToLower(host), true
}

func unsafeDatabasePolicyCharacter(r rune) bool {
	return unicode.IsControl(r) || r >= '\u200b' && r <= '\u200f' ||
		r >= '\u2028' && r <= '\u202e' || r >= '\u2060' && r <= '\u2064' ||
		r >= '\u2066' && r <= '\u2069' || r == '\u061c' || r == '\ufeff' || r == '\u00ad'
}
