// dataflect-audit-receiver accepts authenticated audit events over HTTPS.
package main

import (
	"context"
	"crypto/tls"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"log"
	"net"
	"net/http"
	"os"
	"os/signal"
	"path/filepath"
	"strconv"
	"syscall"
	"time"
)

type installationConfig struct {
	ID              string  `json:"id"`
	TokenSHA256     string  `json:"token_sha256"`
	NextTokenSHA256 *string `json:"next_token_sha256,omitempty"`
}

type receiverConfig struct {
	Version          int                  `json:"version"`
	Listen           string               `json:"listen"`
	Database         string               `json:"database"`
	Certificate      string               `json:"tls_certificate"`
	PrivateKey       string               `json:"tls_private_key"`
	ExpiryCheckpoint string               `json:"expiry_checkpoint,omitempty"`
	Installations    []installationConfig `json:"installations"`
}

func loadConfig(path string) (receiverConfig, error) {
	return loadConfigFrom(path, readReceiverConfig)
}

func loadServingConfig(path string) (receiverConfig, error) {
	return loadConfigFrom(path, readServingReceiverConfig)
}

func loadConfigFrom(path string, read func(string) ([]byte, error)) (receiverConfig, error) {
	var config receiverConfig
	data, err := read(path)
	if err != nil {
		return config, err
	}
	if err := decodeReceiverConfig(data, &config); err != nil {
		return config, fmt.Errorf("invalid receiver configuration")
	}
	_, port, addressError := net.SplitHostPort(config.Listen)
	number, portError := strconv.ParseUint(port, 10, 16)
	if config.Version != 1 || !filepath.IsAbs(config.Database) || !filepath.IsAbs(config.Certificate) ||
		!filepath.IsAbs(config.PrivateKey) || config.ExpiryCheckpoint != "" && !filepath.IsAbs(config.ExpiryCheckpoint) ||
		addressError != nil || portError != nil || number == 0 {
		return config, fmt.Errorf("invalid receiver settings")
	}
	return config, nil
}

func run() error {
	configPath := flag.String("config", "", "absolute path to the receiver JSON configuration")
	verify := flag.Bool("verify", false, "verify an offline audit ledger without modifying it")
	status := flag.Bool("status", false, "report configured installations and their last contact")
	backupPath := flag.String("backup-ledger", "", "capture and verify an audit ledger backup at a new absolute path")
	vaultPath := flag.String("rotate-ledger-backups", "", "capture and retain verified audit backups in a separate private vault")
	keepBackups := flag.Int("keep-backups", 0, "number of verified backups to retain with --rotate-ledger-backups (2–32)")
	retentionPlan := flag.Bool("retention-plan", false, "report timestamped, checkpointed audit history eligible for retention review")
	compactPath := flag.String("compact-ledger", "", "write a verified compacted copy of a stopped audit ledger to a new absolute path")
	before := flag.String("before", "", "consider events received strictly before this RFC3339 timestamp for retention or compaction")
	staleAfter := flag.Duration("stale-after", 5*time.Minute, "classify last contact as stale after this interval (requires --status)")
	flag.String("checkpoints", "", "require the previously recorded checkpoints in this absolute path")
	flag.String("export-checkpoints", "", "save the verified latest checkpoints to a new absolute path")
	flag.Parse()
	if flag.NArg() != 0 {
		return fmt.Errorf("use --config with an absolute receiver configuration path")
	}
	var providedStaleAfter, backup, rotate, compact, keepProvided, beforeProvided bool
	flag.Visit(func(f *flag.Flag) {
		providedStaleAfter = providedStaleAfter || f.Name == "stale-after"
		backup = backup || f.Name == "backup-ledger"
		rotate = rotate || f.Name == "rotate-ledger-backups"
		compact = compact || f.Name == "compact-ledger"
		keepProvided = keepProvided || f.Name == "keep-backups"
		beforeProvided = beforeProvided || f.Name == "before"
	})
	modes := 0
	for _, selected := range []bool{*verify, *status, backup, rotate, *retentionPlan, compact} {
		if selected {
			modes++
		}
	}
	if modes > 1 {
		return fmt.Errorf("select one of --status, --verify, --backup-ledger, --rotate-ledger-backups, --retention-plan or --compact-ledger")
	}
	if beforeProvided && !(*retentionPlan || compact) {
		return fmt.Errorf("--before requires --retention-plan or --compact-ledger")
	}
	if keepProvided && !rotate || rotate && (!filepath.IsAbs(*vaultPath) || !keepProvided || *keepBackups < minRetainedAuditBackups || *keepBackups > maxRetainedAuditBackups) {
		return fmt.Errorf("--rotate-ledger-backups requires an absolute vault path and --keep-backups from 2 through 32")
	}
	if backup && !filepath.IsAbs(*backupPath) {
		return errAuditBackupDestination
	}
	if compact && !filepath.IsAbs(*compactPath) {
		return errAuditCompactDestination
	}
	if providedStaleAfter && (!*status || *staleAfter < time.Second || *staleAfter > 24*time.Hour) {
		return fmt.Errorf("--stale-after requires --status and a duration from 1s to 24h")
	}
	options, err := offlineOptionsFromFlags(flag.CommandLine, *verify, backup || rotate || *retentionPlan || compact)
	if err != nil {
		return err
	}
	if rotate && options.checkpoints == "" {
		return fmt.Errorf("--rotate-ledger-backups requires independently held --checkpoints")
	}
	var cutoff time.Time
	if *retentionPlan || compact {
		if options.checkpoints == "" {
			if compact {
				return errAuditCompactScope
			}
			return errAuditRetentionCheckpoint
		}
		cutoff, err = retentionCutoff(*before, time.Now())
		if err != nil {
			return err
		}
	}
	readConfig := loadServingConfig
	if *verify || *status || backup || rotate || *retentionPlan || compact {
		readConfig = loadConfig
	}
	config, err := readConfig(*configPath)
	if err != nil {
		return err
	}
	if compact {
		signals, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
		defer stop()
		ctx, cancel := context.WithTimeout(signals, auditBackupTimeout)
		defer cancel()
		report, err := compactAuditLedgerWithExpiry(ctx, config.Database, *compactPath, options.checkpoints, config.ExpiryCheckpoint, cutoff)
		if report.Version != 0 {
			if reportErr := json.NewEncoder(os.Stdout).Encode(report); reportErr != nil {
				return fmt.Errorf("the compacted audit ledger was published but its counts could not be reported")
			}
		}
		return err
	}
	if *retentionPlan {
		signals, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
		defer stop()
		ctx, cancel := context.WithTimeout(signals, auditBackupTimeout)
		defer cancel()
		report, err := inspectAuditRetentionWithExpiry(ctx, config.Database, options.checkpoints, config.ExpiryCheckpoint, cutoff)
		if err != nil {
			return err
		}
		if err := json.NewEncoder(os.Stdout).Encode(report); err != nil {
			return fmt.Errorf("could not report the audit ledger retention plan")
		}
		return nil
	}
	if rotate {
		signals, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
		defer stop()
		ctx, cancel := context.WithTimeout(signals, auditBackupTimeout)
		defer cancel()
		report, err := rotateAuditLedgerBackupsWithExpiry(ctx, config.Database, *vaultPath, options.checkpoints, config.ExpiryCheckpoint, *keepBackups, time.Now())
		if report.Backup != "" {
			if reportErr := json.NewEncoder(os.Stdout).Encode(report); reportErr != nil {
				return fmt.Errorf("the audit ledger backup was published but its rotation could not be reported")
			}
		}
		return err
	}
	if backup {
		signals, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
		defer stop()
		ctx, cancel := context.WithTimeout(signals, auditBackupTimeout)
		defer cancel()
		counts, err := backupAuditLedger(ctx, config.Database, *backupPath, options.checkpoints, config.ExpiryCheckpoint)
		if err != nil {
			return err
		}
		if err := json.NewEncoder(os.Stdout).Encode(counts); err != nil {
			return fmt.Errorf("the audit ledger backup was published but its verification counts could not be reported")
		}
		return nil
	}
	if *verify {
		options.expiryPath = config.ExpiryCheckpoint
		counts, err := verifyOfflineLedger(config.Database, options)
		if err != nil {
			return err
		}
		if err := json.NewEncoder(os.Stdout).Encode(counts); err != nil {
			return fmt.Errorf("could not report audit ledger verification")
		}
		return nil
	}
	if *status {
		report, err := readFleetStatus(config, time.Now(), *staleAfter)
		if err != nil {
			return err
		}
		if err := json.NewEncoder(os.Stdout).Encode(report); err != nil {
			return fmt.Errorf("could not report audit receiver status")
		}
		return nil
	}
	cert, err := tls.LoadX509KeyPair(config.Certificate, config.PrivateKey)
	if err != nil {
		return fmt.Errorf("could not load the configured TLS certificate and private key")
	}
	var expiry auditCheckpoint
	if config.ExpiryCheckpoint != "" {
		expiry, err = loadIndependentExpiryCheckpoint(config.Database, config.ExpiryCheckpoint)
		if err != nil {
			return err
		}
	}
	receiver, err := openReceiverWithExpiry(config.Database, config.Installations, expiry)
	if err != nil {
		return err
	}
	defer receiver.db.Close()
	server := http.Server{
		Addr:              config.Listen,
		Handler:           receiver,
		TLSConfig:         &tls.Config{MinVersion: tls.VersionTLS12, Certificates: []tls.Certificate{cert}},
		ReadHeaderTimeout: 5 * time.Second,
		ReadTimeout:       10 * time.Second,
		WriteTimeout:      15 * time.Second,
		IdleTimeout:       30 * time.Second,
		MaxHeaderBytes:    8192,
	}
	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()
	var reload <-chan os.Signal
	if reloadSignal := credentialReloadSignal(); reloadSignal != nil {
		events := make(chan os.Signal, 1)
		signal.Notify(events, reloadSignal)
		defer signal.Stop(events)
		reload = events
	}
	finished := make(chan error, 1)
	go func() { finished <- server.ListenAndServeTLS("", "") }()
	for {
		select {
		case <-ctx.Done():
			deadline, cancel := context.WithTimeout(context.Background(), 15*time.Second)
			defer cancel()
			if err := server.Shutdown(deadline); err != nil {
				_ = server.Close()
				return fmt.Errorf("the HTTPS audit receiver could not finish its shutdown")
			}
			return nil
		case <-reload:
			if ctx.Err() != nil {
				continue
			}
			candidate, err := loadReloadConfig(*configPath, config)
			if err == nil {
				err = receiver.reloadInstallations(candidate.Installations)
			}
			if err != nil {
				log.Printf("audit receiver credential reload rejected: %v", err)
			} else {
				log.Print("audit receiver credentials reloaded")
			}
		case err := <-finished:
			if errors.Is(err, http.ErrServerClosed) {
				return nil
			}
			return fmt.Errorf("the HTTPS audit receiver stopped")
		}
	}
}

func main() {
	if err := run(); err != nil {
		log.Print(err)
		os.Exit(1)
	}
}
