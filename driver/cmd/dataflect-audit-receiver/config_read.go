package main

import (
	"bytes"
	"encoding/json"
	"errors"
	"io"
	"os"
	"path/filepath"
)

const maxReceiverConfigBytes = 64 << 10

var errReceiverConfigFile = errors.New("could not read a trusted receiver configuration file")
var errReceiverReloadSettings = errors.New("receiver reload may change only the installation credentials")

// readReceiverConfig pins the containing directory for the entire read. Valid
// configurations may be group-readable but must be regular files whose write
// permission is restricted to their owner on Unix.
func readReceiverConfig(path string) ([]byte, error) {
	return readRootedReceiverConfig(path, false)
}

func readServingReceiverConfig(path string) ([]byte, error) {
	return readRootedReceiverConfig(path, true)
}

func readRootedReceiverConfig(path string, serving bool) ([]byte, error) {
	if !filepath.IsAbs(path) {
		return nil, errReceiverConfigFile
	}
	path = filepath.Clean(path)
	root, err := os.OpenRoot(filepath.Dir(path))
	if err != nil {
		return nil, errReceiverConfigFile
	}
	defer root.Close()
	if serving {
		parent, err := root.Stat(".")
		if err != nil || !trustedReceiverConfigLocation(parent) {
			return nil, errReceiverConfigFile
		}
	}
	name := filepath.Base(path)
	valid := func(info os.FileInfo) bool {
		return validReceiverConfigFile(info) && (!serving || trustedReceiverConfigLocation(info))
	}
	before, err := root.Lstat(name)
	if err != nil || !valid(before) {
		return nil, errReceiverConfigFile
	}
	file, err := openReceiverConfigLeaf(root, name)
	if err != nil {
		return nil, errReceiverConfigFile
	}
	defer file.Close()
	opened, err := file.Stat()
	if err != nil || !valid(opened) || !sameReceiverConfigFile(before, opened) {
		return nil, errReceiverConfigFile
	}
	data, err := io.ReadAll(io.LimitReader(file, maxReceiverConfigBytes+1))
	if err != nil || int64(len(data)) != opened.Size() || len(data) > maxReceiverConfigBytes {
		return nil, errReceiverConfigFile
	}
	after, err := root.Lstat(name)
	if err != nil || !valid(after) || !sameReceiverConfigFile(opened, after) {
		return nil, errReceiverConfigFile
	}
	return data, nil
}

func sameReceiverConfigFile(before, after os.FileInfo) bool {
	return os.SameFile(before, after) && before.Size() == after.Size() && before.ModTime() == after.ModTime() && before.Mode() == after.Mode()
}

func decodeReceiverConfig(data []byte, config *receiverConfig) error {
	if err := decodeStrictJSON(bytes.NewReader(data), config); err != nil {
		return err
	}
	// The regular decoder cannot distinguish an omitted optional field
	// from explicit null. Reject null for overlap and expiry proof.
	var presence struct {
		ExpiryCheckpoint json.RawMessage `json:"expiry_checkpoint"`
		Installations    []struct {
			NextTokenSHA256 json.RawMessage `json:"next_token_sha256"`
		} `json:"installations"`
	}
	if err := json.Unmarshal(data, &presence); err != nil {
		return err
	}
	if bytes.Equal(presence.ExpiryCheckpoint, []byte("null")) {
		return errors.New("the optional expiry checkpoint cannot be null")
	}
	for _, installation := range presence.Installations {
		if bytes.Equal(installation.NextTokenSHA256, []byte("null")) {
			return errors.New("the optional next credential digest cannot be null")
		}
	}
	return nil
}

func loadReloadConfig(path string, current receiverConfig) (receiverConfig, error) {
	candidate, err := loadServingConfig(path)
	if err != nil {
		return receiverConfig{}, err
	}
	if candidate.Version != current.Version || candidate.Listen != current.Listen || candidate.Database != current.Database ||
		candidate.Certificate != current.Certificate || candidate.PrivateKey != current.PrivateKey || candidate.ExpiryCheckpoint != current.ExpiryCheckpoint {
		return receiverConfig{}, errReceiverReloadSettings
	}
	return candidate, nil
}
