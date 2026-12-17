package main

import (
	"errors"
	"io"
	"os"
	"path/filepath"
	"runtime"
)

const databasePolicyLimit = 16 << 10

var errDatabasePolicyDenied = errors.New("This database write is disabled by the managed database policy.")

type databasePolicy struct {
	managed     bool
	writes      uint8
	classifiers []map[databasePolicyEndpoint]string
}

const (
	writeDevelopment uint8 = 1 << iota
	writeStaging
)

func databaseWriteBit(environment string) uint8 {
	switch environment {
	case "development":
		return writeDevelopment
	case "staging":
		return writeStaging
	default:
		return 0
	}
}

func readDatabasePolicyFile(path string, optional bool) (databasePolicy, error) {
	if !filepath.IsAbs(path) {
		return databasePolicy{}, errDatabasePolicyDenied
	}
	metadata, err := os.Lstat(path)
	if optional && errors.Is(err, os.ErrNotExist) {
		return databasePolicy{}, nil
	}
	if err != nil || !metadata.Mode().IsRegular() || metadata.Size() > databasePolicyLimit {
		return databasePolicy{}, errDatabasePolicyDenied
	}
	file, err := openDatabasePolicyFile(path)
	if err != nil {
		return databasePolicy{}, errDatabasePolicyDenied
	}
	defer file.Close()
	opened, err := file.Stat()
	if err != nil || !opened.Mode().IsRegular() || !os.SameFile(metadata, opened) {
		return databasePolicy{}, errDatabasePolicyDenied
	}
	return readOpenedDatabasePolicy(path, file, opened)
}

func readOpenedDatabasePolicy(path string, file *os.File, opened os.FileInfo) (databasePolicy, error) {
	data, err := io.ReadAll(io.LimitReader(file, databasePolicyLimit+1))
	if err != nil {
		return databasePolicy{}, errDatabasePolicyDenied
	}
	after, err := file.Stat()
	if err != nil || after.Size() != opened.Size() || int64(len(data)) != after.Size() || !after.ModTime().Equal(opened.ModTime()) {
		return databasePolicy{}, errDatabasePolicyDenied
	}
	policy, err := decodeDatabasePolicy(data)
	if err != nil {
		return databasePolicy{}, err
	}
	current, err := openDatabasePolicyFile(path)
	if err != nil {
		return databasePolicy{}, errDatabasePolicyDenied
	}
	defer current.Close()
	reached, err := current.Stat()
	if err != nil || !reached.Mode().IsRegular() || !os.SameFile(opened, reached) ||
		opened.Size() != reached.Size() || !opened.ModTime().Equal(reached.ModTime()) {
		return databasePolicy{}, errDatabasePolicyDenied
	}
	return policy, nil
}

func readMachineDatabasePolicyFile(path string) (databasePolicy, error) {
	if !filepath.IsAbs(path) {
		return databasePolicy{}, errDatabasePolicyDenied
	}
	path = filepath.Clean(path)
	file, err := openMachineDatabasePolicyFile(path)
	if err != nil {
		return databasePolicy{}, errDatabasePolicyDenied
	}
	if file == nil {
		return databasePolicy{}, nil
	}
	defer file.Close()
	opened, err := file.Stat()
	if err != nil || !opened.Mode().IsRegular() || opened.Size() > databasePolicyLimit {
		return databasePolicy{}, errDatabasePolicyDenied
	}
	return readOpenedDatabasePolicy(path, file, opened)
}

func loadDatabasePolicy(system string, supplemental *string) (databasePolicy, error) {
	base, err := readDatabasePolicyFile(system, true)
	return addSupplementalDatabasePolicy(base, err, supplemental)
}

func addSupplementalDatabasePolicy(base databasePolicy, err error, supplemental *string) (databasePolicy, error) {
	if err != nil || supplemental == nil {
		return base, err
	}
	extra, err := readDatabasePolicyFile(*supplemental, false)
	if err != nil || !base.managed {
		return extra, err
	}
	return databasePolicy{managed: true, writes: base.writes & extra.writes, classifiers: append(base.classifiers, extra.classifiers...)}, nil
}

func currentDatabasePolicy() (databasePolicy, error) {
	base, err := currentMachineDatabasePolicy()
	if path, configured := os.LookupEnv("DATAFLECT_DATABASE_POLICY"); configured {
		return addSupplementalDatabasePolicy(base, err, &path)
	}
	return base, err
}

func currentMachineDatabasePolicy() (databasePolicy, error) {
	var system string
	switch runtime.GOOS {
	case "darwin":
		system = "/Library/Application Support/Dataflect/database-policy.json"
	case "linux":
		system = "/etc/dataflect/database-policy.json"
	case "windows":
		system = windowsSystemDatabasePolicy()
	default:
		return databasePolicy{}, errDatabasePolicyDenied
	}
	return readMachineDatabasePolicyFile(system)
}

func checkSQLServerRowWritePolicy(config source, environment string) error {
	machine, err := currentMachineDatabasePolicy()
	if err != nil {
		return errDatabasePolicyDenied
	}
	var supplemental *string
	if path, configured := os.LookupEnv("DATAFLECT_DATABASE_POLICY"); configured {
		supplemental = &path
	}
	return authorizeSQLServerRowWrite(machine, supplemental, config, environment)
}

func authorizeSQLServerRowWrite(machine databasePolicy, supplemental *string, config source, environment string) error {
	// Only an exact rule in protected machine policy can grant SQL Server row writes.
	if config.Engine != "sqlserver" || !machine.managed || len(machine.classifiers) == 0 || !machine.allows(config, environment) {
		return errDatabasePolicyDenied
	}
	effective, err := addSupplementalDatabasePolicy(machine, nil, supplemental)
	if err != nil || !effective.allows(config, environment) {
		return errDatabasePolicyDenied
	}
	return nil
}

func validateWriteEnvironment(req request) error {
	if req.WriteEnvironment == nil {
		return nil
	}
	if req.Source.Engine != "postgres" || req.NativeReview != nil || databaseWriteBit(*req.WriteEnvironment) == 0 ||
		(req.Operation != "plan" && req.Operation != "apply") || req.Source.ReadOnly {
		return errDatabasePolicyDenied
	}
	if req.Operation == "plan" && req.ReviewedChangeDigest != "" ||
		req.Operation == "apply" && !validNativeTransferDigest(req.ReviewedChangeDigest) {
		return errDatabasePolicyDenied
	}
	return nil
}

func enforceDatabaseWritePolicy(req request) error {
	_, err := checkDatabaseWritePolicy(req)
	return err
}

func enforceClassifiedDatabaseCommit(req request, scoped bool) error {
	required, err := checkDatabaseWritePolicy(req)
	if err != nil || required && !scoped {
		return errDatabasePolicyDenied
	}
	return nil
}

func checkDatabaseWritePolicy(req request) (bool, error) {
	if req.Source.Engine != "postgres" && req.Source.Engine != "mysql" {
		return false, nil
	}
	var environment string
	switch req.Operation {
	case "apply":
		if req.Source.Engine == "postgres" && req.WriteEnvironment != nil {
			environment = *req.WriteEnvironment
		} else if req.Source.Engine == "mysql" && req.NativeReview != nil {
			environment = *req.NativeReview
		}
	case "import-csv", "import-jsonl":
		// Legacy import receipts do not encode a reviewed environment.
	case nativeImportApply:
		if req.NativeImport != nil {
			environment = req.NativeImport.Environment
		}
	case nativeSQLWriteApply:
		if req.NativeSQLWrite != nil {
			environment = req.NativeSQLWrite.Environment
		}
	case nativeMigrationReview, nativeMigrationApply:
		if req.NativeMigration != nil {
			environment = req.NativeMigration.Environment
		}
	case nativeDataTransferOperation:
		if req.NativeDataTransfer != nil {
			environment = req.NativeDataTransfer.Environment
		}
	default:
		return false, nil
	}
	policy, err := currentDatabasePolicy()
	if err != nil || !policy.allows(req.Source, environment) {
		return false, errDatabasePolicyDenied
	}
	return len(policy.classifiers) != 0, nil
}

func (policy databasePolicy) allows(config source, environment string) bool {
	if !policy.managed {
		return true
	}
	if policy.writes&databaseWriteBit(environment) == 0 {
		return false
	}
	if len(policy.classifiers) == 0 {
		return true
	}
	identity, valid := policyEndpointIdentity(config.Engine, config.Host, config.Port, config.Database, config.SSHBastion)
	if !valid {
		return false
	}
	for _, rules := range policy.classifiers {
		if rules[identity] != environment {
			return false
		}
	}
	return true
}

func databasePolicyDeniedResponse() response {
	return response{PolicyDenied: true, Error: errDatabasePolicyDenied.Error()}
}
