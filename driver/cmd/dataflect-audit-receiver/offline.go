package main

import (
	"context"
	"crypto/rand"
	"encoding/json"
	"errors"
	"flag"
	"os"
	"path/filepath"
	"runtime"
)

type offlineOptions struct {
	checkpoints string
	export      string
	expiryPath  string
}

func offlineOptionsFromFlags(flags *flag.FlagSet, verify, readCheckpoints bool) (offlineOptions, error) {
	var options offlineOptions
	var invalid bool
	flags.Visit(func(f *flag.Flag) {
		path := f.Value.String()
		switch f.Name {
		case "checkpoints":
			options.checkpoints = path
			invalid = invalid || !verify && !readCheckpoints
		case "export-checkpoints":
			options.export = path
			invalid = invalid || !verify
		default:
			return
		}
		invalid = invalid || !filepath.IsAbs(path)
	})
	if invalid {
		return offlineOptions{}, errors.New("checkpoint comparison requires --verify, --backup-ledger, --rotate-ledger-backups, --retention-plan or --compact-ledger and an absolute path; checkpoint export requires --verify and an absolute path")
	}
	return options, nil
}

func verifyOfflineLedger(path string, options offlineOptions) (verificationCounts, error) {
	if options == (offlineOptions{}) {
		return verifyLedger(path)
	}
	var expected auditCheckpoint
	if options.checkpoints != "" {
		checkpoint, err := loadCheckpointFile(options.checkpoints)
		if err != nil {
			return verificationCounts{}, err
		}
		expected = checkpoint
	}
	var expiry auditCheckpoint
	if options.expiryPath != "" {
		var err error
		expiry, err = loadIndependentExpiryCheckpoint(path, options.expiryPath)
		if err != nil {
			return verificationCounts{}, err
		}
	}
	counts, latest, err := verifyLedgerFileWithExpiry(context.Background(), path, expected, expiry, options.export != "")
	if err != nil {
		return verificationCounts{}, err
	}
	if options.export != "" {
		if len(latest.Heads) == 0 {
			return verificationCounts{}, errors.New("cannot export checkpoints from an empty audit ledger")
		}
		if err := publishCheckpointFile(options.export, latest); err != nil {
			return verificationCounts{}, err
		}
	}
	return counts, nil
}

var errCheckpointPath = errors.New("checkpoints require an absolute path in a private directory")
var errCheckpointRead = errors.New("could not read the private audit checkpoint file")
var errCheckpointWrite = errors.New("could not publish the audit checkpoint file")

func checkpointDirectory(path string) (*os.Root, string, error) {
	if !filepath.IsAbs(path) {
		return nil, "", errCheckpointPath
	}
	path = filepath.Clean(path)
	root, err := os.OpenRoot(filepath.Dir(path))
	if err != nil {
		return nil, "", errCheckpointPath
	}
	info, err := root.Stat(".")
	if err != nil || !info.IsDir() || runtime.GOOS != "windows" && info.Mode().Perm()&0o077 != 0 {
		root.Close()
		return nil, "", errCheckpointPath
	}
	return root, filepath.Base(path), nil
}

func loadCheckpointFile(path string) (auditCheckpoint, error) {
	root, name, err := checkpointDirectory(path)
	if err != nil {
		return auditCheckpoint{}, err
	}
	defer root.Close()
	before, err := root.Lstat(name)
	if err != nil || !validLedgerFile(before) || before.Size() > maxAuditCheckpointBytes {
		return auditCheckpoint{}, errCheckpointRead
	}
	file, err := root.Open(name)
	if err != nil {
		return auditCheckpoint{}, errCheckpointRead
	}
	defer file.Close()
	opened, err := file.Stat()
	if err != nil || !validLedgerFile(opened) || !sameLedgerFile(before, opened) {
		return auditCheckpoint{}, errCheckpointRead
	}
	checkpoint, err := readAuditCheckpoint(file)
	if err != nil {
		return auditCheckpoint{}, err
	}
	after, err := root.Lstat(name)
	if err != nil || !validLedgerFile(after) || !sameLedgerFile(opened, after) {
		return auditCheckpoint{}, errCheckpointRead
	}
	return checkpoint, nil
}

func publishCheckpointFile(path string, checkpoint auditCheckpoint) error {
	if !checkpoint.valid() {
		return errInvalidAuditCheckpoint
	}
	root, name, err := checkpointDirectory(path)
	if err != nil {
		return err
	}
	defer root.Close()
	temporary := ".audit-checkpoint-" + rand.Text()
	file, err := root.OpenFile(temporary, os.O_WRONLY|os.O_CREATE|os.O_EXCL, 0o600)
	if err != nil {
		return errCheckpointWrite
	}
	defer root.Remove(temporary)
	defer file.Close()
	if err := json.NewEncoder(file).Encode(checkpoint); err != nil {
		return errCheckpointWrite
	}
	if err := file.Sync(); err != nil {
		return errCheckpointWrite
	}
	if err := file.Close(); err != nil {
		return errCheckpointWrite
	}
	// Link a complete file into the destination without overwriting any object.
	if err := root.Link(temporary, name); err != nil {
		if errors.Is(err, os.ErrExist) {
			return errors.New("audit checkpoint destination already exists")
		}
		return errCheckpointWrite
	}
	if err := root.Remove(temporary); err != nil {
		return errors.New("audit checkpoint was published but its temporary link could not be removed")
	}
	if runtime.GOOS == "windows" {
		return nil
	}
	directory, err := root.Open(".")
	if err == nil {
		defer directory.Close()
		err = directory.Sync()
	}
	if err != nil {
		return errors.New("audit checkpoint was published but its directory could not be synchronized")
	}
	return nil
}
