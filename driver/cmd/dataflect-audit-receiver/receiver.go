package main

import (
	"context"
	"crypto/sha256"
	"crypto/subtle"
	"database/sql"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"mime"
	"net/http"
	"net/url"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"sync"
	"time"

	sqlite "github.com/mattn/go-sqlite3"
)

const (
	eventsPath       = "/v1/audit/events"
	headPath         = "/v1/audit/head"
	heartbeatPath    = "/v1/audit/heartbeat"
	maxInstallations = 256
)

var errConflict = errors.New("audit sequence or operation conflict")
var errCredentialsChanged = errors.New("audit credentials changed before dispatch")

type collector struct {
	db            *sql.DB
	credentialsMu sync.RWMutex
	credentials   *credentialSnapshot
	capacity      chan struct{}
}

type credentialSnapshot struct {
	tokens map[string]credentialPair
}

type credentialPair struct {
	primary, next [sha256.Size]byte
	hasNext       bool
}

func newCredentialSnapshot(installations []installationConfig) (*credentialSnapshot, error) {
	if installations == nil || len(installations) > maxInstallations {
		return nil, fmt.Errorf("invalid receiver installations")
	}
	credentials := make(map[string]credentialPair, len(installations))
	uniqueTokens := make(map[string]bool, len(installations)*2)
	readToken := func(text string, key *[sha256.Size]byte) bool {
		if !hexString(text, digestSize) || uniqueTokens[text] {
			return false
		}
		if _, err := hex.Decode(key[:], []byte(text)); err != nil {
			return false
		}
		uniqueTokens[text] = true
		return true
	}
	for _, item := range installations {
		if !hexString(item.ID, installationSize) {
			return nil, fmt.Errorf("invalid receiver installation identity")
		}
		if _, duplicate := credentials[item.ID]; duplicate {
			return nil, fmt.Errorf("duplicate receiver installation")
		}
		pair := credentialPair{hasNext: item.NextTokenSHA256 != nil}
		if !readToken(item.TokenSHA256, &pair.primary) || pair.hasNext && !readToken(*item.NextTokenSHA256, &pair.next) {
			return nil, fmt.Errorf("invalid or duplicate receiver token digest")
		}
		credentials[item.ID] = pair
	}
	return &credentialSnapshot{tokens: credentials}, nil
}

func (receiver *collector) reloadInstallations(installations []installationConfig) error {
	credentials, err := newCredentialSnapshot(installations)
	if err != nil {
		return err
	}
	receiver.credentialsMu.Lock()
	defer receiver.credentialsMu.Unlock()
	receiver.credentials = credentials
	return nil
}

func openReceiver(path string, installations []installationConfig) (*collector, error) {
	return openReceiverWithExpiry(path, installations, auditCheckpoint{})
}

func openReceiverWithExpiry(path string, installations []installationConfig, expiry auditCheckpoint) (*collector, error) {
	credentials, err := newCredentialSnapshot(installations)
	if err != nil {
		return nil, err
	}
	hasExpiry := expiry.Version != 0 || expiry.Heads != nil || expiry.ReceiptTimeDigests != nil || expiry.OperationDigests != nil
	if hasExpiry && (expiry.Version != auditOperationCheckpointVersion || !expiry.valid()) {
		return nil, errAuditExpiryProof
	}
	path, created, err := privateDatabasePath(path, !hasExpiry)
	if err != nil {
		return nil, err
	}
	parameters := url.Values{
		"mode": {"rw"}, "_busy_timeout": {"2500"},
		"_synchronous": {"FULL"}, "_txlock": {"immediate"},
	}
	db, err := sql.Open("sqlite3", ledgerURI(path, parameters))
	if err != nil {
		return nil, fmt.Errorf("could not open audit ledger")
	}
	db.SetMaxOpenConns(1)
	timeout := 5 * time.Second
	if hasExpiry {
		timeout = auditBackupTimeout
	}
	initialize, cancelInitialize := context.WithTimeout(context.Background(), timeout)
	defer cancelInitialize()
	if err := initializeLedger(initialize, db, created, expiry); err != nil {
		db.Close()
		return nil, fmt.Errorf("could not initialize audit ledger: %w", err)
	}
	return &collector{db: db, credentials: credentials, capacity: make(chan struct{}, 32)}, nil
}

func ledgerURI(path string, parameters url.Values) string {
	location := url.URL{Scheme: "file", Path: filepath.ToSlash(path), RawQuery: parameters.Encode()}
	if runtime.GOOS == "windows" && !strings.HasPrefix(location.Path, "/") {
		location.Path = "/" + location.Path
	}
	return location.String()
}

func privateDatabasePath(path string, allowCreate bool) (string, bool, error) {
	if !filepath.IsAbs(path) {
		return "", false, fmt.Errorf("an absolute audit ledger path is required")
	}
	path = filepath.Clean(path)
	parent, err := os.Lstat(filepath.Dir(path))
	if err != nil || !parent.IsDir() || runtime.GOOS != "windows" && parent.Mode().Perm()&0o077 != 0 {
		return "", false, fmt.Errorf("the audit ledger requires a private directory")
	}
	var created bool
	if allowCreate {
		file, err := os.OpenFile(path, os.O_CREATE|os.O_EXCL|os.O_WRONLY, 0o600)
		created = err == nil
		switch {
		case created:
			if file.Close() != nil {
				return "", false, fmt.Errorf("could not create the private audit ledger")
			}
		case errors.Is(err, os.ErrExist):
		default:
			return "", false, fmt.Errorf("could not create the private audit ledger")
		}
	}
	info, err := os.Lstat(path)
	if err != nil || !info.Mode().IsRegular() || runtime.GOOS != "windows" && info.Mode().Perm()&0o077 != 0 {
		return "", false, fmt.Errorf("the audit ledger must be a private regular file")
	}
	return path, created, nil
}

type authorization struct {
	installation string
	digest       [sha256.Size]byte
}

func (credentials *credentialSnapshot) authorizes(auth authorization) bool {
	expected, known := credentials.tokens[auth.installation]
	primaryMatches := subtle.ConstantTimeCompare(auth.digest[:], expected.primary[:]) == 1
	nextMatches := subtle.ConstantTimeCompare(auth.digest[:], expected.next[:]) == 1
	return known && (primaryMatches || expected.hasNext && nextMatches)
}

func (receiver *collector) authenticate(request *http.Request) (authorization, bool) {
	identity := request.Header.Values(installationField)
	auth := request.Header.Values("Authorization")
	if len(identity) != 1 || !hexString(identity[0], installationSize) || len(auth) != 1 {
		return authorization{}, false
	}
	token, present := strings.CutPrefix(auth[0], "Bearer ")
	if !present || !hexString(token, digestSize) {
		return authorization{}, false
	}
	authorized := authorization{installation: identity[0], digest: sha256.Sum256([]byte(token))}
	receiver.credentialsMu.RLock()
	defer receiver.credentialsMu.RUnlock()
	return authorized, receiver.credentials.authorizes(authorized)
}

func authenticationRequired(writer http.ResponseWriter) {
	writer.Header().Set("WWW-Authenticate", "Bearer")
	http.Error(writer, "authentication required", http.StatusUnauthorized)
}

func (receiver *collector) ServeHTTP(writer http.ResponseWriter, request *http.Request) {
	writer.Header().Set("Cache-Control", "no-store")
	writer.Header().Set("X-Content-Type-Options", "nosniff")
	if request.TLS == nil || request.URL.RawQuery != "" || request.URL.ForceQuery {
		http.Error(writer, "invalid request", http.StatusBadRequest)
		return
	}
	path := request.URL.EscapedPath()
	var verb string
	switch path {
	case eventsPath, heartbeatPath:
		verb = http.MethodPost
	case headPath:
		verb = http.MethodGet
	default:
		http.NotFound(writer, request)
		return
	}
	if request.Method != verb {
		writer.Header().Set("Allow", verb)
		http.Error(writer, "method not allowed", http.StatusMethodNotAllowed)
		return
	}
	auth, authorized := receiver.authenticate(request)
	if !authorized {
		authenticationRequired(writer)
		return
	}
	select {
	case receiver.capacity <- struct{}{}:
		defer func() { <-receiver.capacity }()
	default:
		http.Error(writer, "audit ledger unavailable", http.StatusServiceUnavailable)
		return
	}

	var message envelope
	var canonical []byte
	if path != eventsPath {
		if request.ContentLength != 0 || len(request.TransferEncoding) != 0 {
			http.Error(writer, "invalid request", http.StatusBadRequest)
			return
		}
	} else {
		contentType, params, parseError := mime.ParseMediaType(request.Header.Get("Content-Type"))
		charset, specified := params["charset"]
		if parseError != nil || contentType != "application/json" ||
			len(params) > 1 || len(params) == 1 && (!specified || !strings.EqualFold(charset, "utf-8")) ||
			request.Header.Get("Content-Encoding") != "" {
			http.Error(writer, "invalid request", http.StatusBadRequest)
			return
		}
		request.Body = http.MaxBytesReader(writer, request.Body, maxEnvelopeBytes)
		if decodeStrictJSON(request.Body, &message) != nil {
			http.Error(writer, "invalid audit envelope", http.StatusBadRequest)
			return
		}
		var canonicalError error
		canonical, canonicalError = message.canonical(auth.installation)
		if canonicalError != nil {
			http.Error(writer, "invalid audit envelope", http.StatusBadRequest)
			return
		}
	}
	ctx, cancel := context.WithTimeout(request.Context(), 5*time.Second)
	defer cancel()
	result, err := receiver.dispatch(ctx, path, auth, message, canonical)
	switch {
	case errors.Is(err, errCredentialsChanged):
		authenticationRequired(writer)
	case errors.Is(err, errConflict):
		http.Error(writer, "audit sequence or operation conflict", http.StatusConflict)
	case err != nil:
		http.Error(writer, "audit ledger unavailable", http.StatusServiceUnavailable)
	default:
		writer.Header().Set("Content-Type", "application/json")
		_ = json.NewEncoder(writer).Encode(result)
	}
}

func (receiver *collector) dispatch(ctx context.Context, path string, auth authorization, message envelope, canonical []byte) (receipt, error) {
	// A slow body cannot keep a revoked credential active. Recheck after
	// parsing it and hold the read lock until the SQLite operation resolves.
	receiver.credentialsMu.RLock()
	defer receiver.credentialsMu.RUnlock()
	if !receiver.credentials.authorizes(auth) {
		return receipt{}, errCredentialsChanged
	}
	switch path {
	case headPath:
		return readHead(ctx, receiver.db, auth.installation)
	case heartbeatPath:
		return receiver.recordHeartbeat(ctx, auth.installation, time.Now().UnixMilli())
	default:
		return receiver.append(ctx, message, canonical)
	}
}

type queryRow interface {
	QueryRowContext(context.Context, string, ...any) *sql.Row
}

func readHead(ctx context.Context, db queryRow, id string) (receipt, error) {
	result := receipt{Version: wireVersion, Installation: id, Digest: emptyDigest}
	err := db.QueryRowContext(ctx, "SELECT sequence, digest FROM audit_events WHERE installation=? ORDER BY sequence DESC LIMIT 1", id).Scan(&result.Sequence, &result.Digest)
	if errors.Is(err, sql.ErrNoRows) {
		err = nil
	}
	return result, err
}

func (receiver *collector) append(ctx context.Context, message envelope, canonical []byte) (receipt, error) {
	result := receipt{Version: wireVersion, Installation: message.Installation, Sequence: message.Sequence, Digest: message.Digest}
	tx, err := receiver.db.BeginTx(ctx, nil)
	if err != nil {
		return result, err
	}
	defer tx.Rollback()
	head, err := readHead(ctx, tx, message.Installation)
	if err != nil {
		return result, err
	}
	if message.Sequence <= head.Sequence {
		var storedDigest string
		err := tx.QueryRowContext(ctx, "SELECT digest FROM audit_events WHERE installation=? AND sequence=?", message.Installation, message.Sequence).Scan(&storedDigest)
		if errors.Is(err, sql.ErrNoRows) || err == nil && storedDigest != message.Digest {
			return result, errConflict
		}
		return result, err
	}
	if message.Sequence != head.Sequence+1 || message.PreviousDigest != head.Digest {
		return result, errConflict
	}
	phase := 0
	if message.Event.Outcome != "started" {
		phase = 1
		var prior []byte
		err := tx.QueryRowContext(ctx, "SELECT event FROM audit_events WHERE installation=? AND operation_id=? AND phase=0",
			message.Installation, message.Event.ID).Scan(&prior)
		if errors.Is(err, sql.ErrNoRows) {
			return result, errConflict
		}
		if err != nil {
			return result, err
		}
		if len(prior) == 0 {
			// The earlier operation is closed and its body was expired.
			return result, errConflict
		}
		var started auditEvent
		if err := json.Unmarshal(prior, &started); err != nil {
			return result, err
		}
		if !message.Event.matchesStart(started) {
			return result, errConflict
		}
	}
	_, err = tx.ExecContext(ctx, `INSERT INTO audit_events (installation,sequence,digest,previous_digest,operation_id,phase,event)
		VALUES (?,?,?,?,?,?,?)`, message.Installation, message.Sequence, message.Digest, message.PreviousDigest, message.Event.ID, phase, canonical)
	if err != nil {
		var constraint sqlite.Error
		if errors.As(err, &constraint) && constraint.ExtendedCode == sqlite.ErrConstraintUnique {
			return result, errConflict
		}
		return result, err
	}
	if _, err := tx.ExecContext(ctx, `INSERT INTO audit_receipt_times (installation,sequence,received_at_ms) VALUES (?,?,?)`,
		message.Installation, message.Sequence, time.Now().UnixMilli()); err != nil {
		return result, err
	}
	return result, tx.Commit()
}
