package main

import (
	"bytes"
	"crypto/sha256"
	"encoding/binary"
	"encoding/hex"
	"encoding/json"
	"errors"
	"io"
	"math"
	"strconv"
	"strings"
	"unicode/utf8"
)

const (
	wireVersion       = 1
	installationSize  = 32
	digestSize        = 64
	emptyDigest       = "0000000000000000000000000000000000000000000000000000000000000000"
	installationField = "X-Dataflect-Installation"
	maxEnvelopeBytes  = 4096
)

type auditEvent struct {
	ID          string          `json:"id"`
	Operation   string          `json:"operation"`
	Outcome     string          `json:"outcome"`
	Engine      string          `json:"engine"`
	Environment string          `json:"environment"`
	StartedAt   uint64          `json:"started_at_ms"`
	FinishedAt  json.RawMessage `json:"finished_at_ms,omitempty"`
}

type envelope struct {
	Version        int        `json:"version"`
	Installation   string     `json:"installation"`
	Sequence       uint64     `json:"sequence"`
	PreviousDigest string     `json:"previous_digest"`
	Event          auditEvent `json:"event"`
	Digest         string     `json:"digest"`
}

type receipt struct {
	Version      int    `json:"version"`
	Installation string `json:"installation"`
	Sequence     uint64 `json:"sequence"`
	Digest       string `json:"digest"`
}

var errInvalidEnvelope = errors.New("invalid audit envelope")

func hexString(value string, size int) bool {
	if len(value) != size {
		return false
	}
	for i := range value {
		if (value[i] < '0' || value[i] > '9') && (value[i] < 'a' || value[i] > 'f') {
			return false
		}
	}
	return true
}

func (event *auditEvent) canonical() ([]byte, error) {
	if !hexString(event.ID, installationSize) || event.StartedAt == 0 {
		return nil, errInvalidEnvelope
	}
	switch event.Operation {
	case "row_edit", "import", "sql_write", "transfer", "restore", "migration":
	default:
		return nil, errInvalidEnvelope
	}
	switch event.Engine {
	case "postgres", "mysql":
	case "sqlserver":
		if event.Operation != "row_edit" {
			return nil, errInvalidEnvelope
		}
	default:
		return nil, errInvalidEnvelope
	}
	switch event.Environment {
	case "development", "staging", "production", "unclassified":
	default:
		return nil, errInvalidEnvelope
	}
	switch event.Outcome {
	case "started":
		if event.FinishedAt != nil {
			return nil, errInvalidEnvelope
		}
	case "applied", "denied", "rejected", "not_started", "created_unrestored", "unknown":
		finished, err := strconv.ParseUint(string(event.FinishedAt), 10, 64)
		if err != nil || finished < event.StartedAt {
			return nil, errInvalidEnvelope
		}
		event.FinishedAt = strconv.AppendUint(nil, finished, 10)
	default:
		return nil, errInvalidEnvelope
	}
	return json.Marshal(event)
}

func (event auditEvent) matchesStart(start auditEvent) bool {
	return start.Outcome == "started" && start.ID == event.ID && start.Operation == event.Operation &&
		start.Engine == event.Engine && start.Environment == event.Environment && start.StartedAt == event.StartedAt
}

func (message *envelope) canonical(installation string) ([]byte, error) {
	if message.Version != wireVersion || message.Installation != installation || message.Sequence == 0 || message.Sequence > math.MaxInt64 ||
		!hexString(message.PreviousDigest, digestSize) || !hexString(message.Digest, digestSize) {
		return nil, errInvalidEnvelope
	}
	canonical, err := message.Event.canonical()
	if err != nil || message.Digest != eventDigest(installation, message.Sequence, message.PreviousDigest, canonical) {
		return nil, errInvalidEnvelope
	}
	return canonical, nil
}

func eventDigest(installation string, sequence uint64, previous string, event []byte) string {
	digest := sha256.New()
	digest.Write([]byte("codeyard-audit-event-v1\x00"))
	digest.Write([]byte(installation))
	digest.Write(binary.BigEndian.AppendUint64(nil, sequence))
	digest.Write([]byte(previous))
	digest.Write(event)
	return hex.EncodeToString(digest.Sum(nil))
}

func decodeStrictJSON(reader io.Reader, value any) error {
	data, err := io.ReadAll(reader)
	if err != nil || !utf8.Valid(data) || !json.Valid(data) {
		return errInvalidEnvelope
	}
	shape := json.NewDecoder(bytes.NewReader(data))
	shape.UseNumber()
	if err := uniqueJSONMembers(shape, 0); err != nil {
		return err
	}
	decoder := json.NewDecoder(bytes.NewReader(data))
	decoder.DisallowUnknownFields()
	if err := decoder.Decode(value); err != nil {
		return errInvalidEnvelope
	}
	return nil
}

func uniqueJSONMembers(decoder *json.Decoder, depth int) error {
	if depth > 5 {
		return errInvalidEnvelope
	}
	token, err := decoder.Token()
	if err != nil {
		return errInvalidEnvelope
	}
	switch token {
	case json.Delim('{'):
		keys := make(map[string]bool)
		for decoder.More() {
			key, err := decoder.Token()
			name, ok := key.(string)
			if err != nil || !ok || keys[name] || name != strings.ToLower(name) {
				return errInvalidEnvelope
			}
			keys[name] = true
			if err := uniqueJSONMembers(decoder, depth+1); err != nil {
				return err
			}
		}
	case json.Delim('['):
		for decoder.More() {
			if err := uniqueJSONMembers(decoder, depth+1); err != nil {
				return err
			}
		}
	default:
		return nil
	}
	if _, err := decoder.Token(); err != nil {
		return errInvalidEnvelope
	}
	return nil
}
