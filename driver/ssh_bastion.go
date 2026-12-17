package main

import (
	"context"
	"database/sql/driver"
	"errors"
	"io"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"sync"
	"sync/atomic"
	"syscall"
	"time"
)

type sshIssue struct {
	Code string `json:"code"`
}

func (issue *sshIssue) Error() string {
	switch issue.Code {
	case "invalid_alias":
		return "Enter a valid OpenSSH host alias."
	case "tls_required":
		return "An SSH bastion requires verified database TLS."
	case "client_unavailable":
		return "The system OpenSSH client or selected configuration is unavailable."
	default:
		return "The SSH bastion could not connect to the database endpoint."
	}
}

type sshBastion struct {
	executable  string
	config      string
	alias       string
	endpoint    string
	environment []string
}

func configuredSSHBastion(source source, endpoint string) (*sshBastion, error) {
	if source.SSHBastion == "" {
		return nil, nil
	}
	if !validSSHBastionAlias(source.SSHBastion) || source.Engine != "postgres" && source.Engine != "mysql" {
		return nil, &sshIssue{"invalid_alias"}
	}
	if source.LocalPlaintext {
		return nil, &sshIssue{"tls_required"}
	}
	executable, environment := systemOpenSSH()
	if info, err := os.Stat(executable); err != nil || !info.Mode().IsRegular() {
		return nil, &sshIssue{"client_unavailable"}
	}
	config := os.Getenv("DATAFLECT_SSH_CONFIG")
	if config != "" {
		if !filepath.IsAbs(config) {
			return nil, &sshIssue{"client_unavailable"}
		}
		if info, err := os.Stat(config); err != nil || !info.Mode().IsRegular() {
			return nil, &sshIssue{"client_unavailable"}
		}
	}
	return &sshBastion{executable, config, source.SSHBastion, endpoint, environment}, nil
}

func validSSHBastionAlias(alias string) bool {
	if len(alias) == 0 || len(alias) > 128 {
		return false
	}
	for i := range len(alias) {
		b := alias[i]
		if b >= 'a' && b <= 'z' || b >= 'A' && b <= 'Z' || b >= '0' && b <= '9' {
			continue
		}
		if i == 0 || b != '.' && b != '_' && b != '-' {
			return false
		}
	}
	return true
}

func (bastion *sshBastion) arguments() []string {
	// Command-line values take precedence over per-host settings. A single
	// direct stdio forwarding channel needs neither a local port nor a shell
	// on the bastion. Each connection authenticates and verifies its host.
	args := []string{
		"-o", "IgnoreUnknown=KnownHostsCommand,ForkAfterAuthentication,StdinNull,ChannelTimeout",
		"-o", "BatchMode=yes",
		"-o", "PreferredAuthentications=publickey",
		"-o", "StrictHostKeyChecking=yes",
		"-o", "VerifyHostKeyDNS=no",
		"-o", "KnownHostsCommand=none",
		"-o", "UpdateHostKeys=no",
		"-o", "ControlMaster=no",
		"-o", "ControlPath=none",
		"-o", "ControlPersist=no",
		"-o", "ProxyJump=none",
		"-o", "ProxyCommand=none",
		"-o", "PermitLocalCommand=no",
		"-o", "ForwardAgent=no",
		"-o", "ForwardX11=no",
		"-o", "ForkAfterAuthentication=no",
		"-o", "StdinNull=no",
		"-o", "RequestTTY=no",
		"-o", "ExitOnForwardFailure=yes",
		"-o", "ClearAllForwardings=yes",
		"-o", "ConnectionAttempts=1",
		"-o", "ConnectTimeout=5",
		"-o", "ServerAliveInterval=10",
		"-o", "ServerAliveCountMax=2",
		"-o", "ChannelTimeout=direct-tcpip=120s",
	}
	if bastion.config != "" {
		args = append(args, "-F", bastion.config)
	}
	return append(args, "-W", bastion.endpoint, "--", bastion.alias)
}

type sshDialObservation struct {
	noForward atomic.Bool
}

type sshDialKey struct{}

type sshDatabaseConnector struct {
	driver.Connector
}

func (connector sshDatabaseConnector) Connect(ctx context.Context) (driver.Conn, error) {
	observation := &sshDialObservation{}
	connection, err := connector.Connector.Connect(context.WithValue(ctx, sshDialKey{}, observation))
	if err != nil && ctx.Err() == nil && observation.noForward.Load() {
		// MySQL can replace underlying packet read errors with a generic
		// invalid-connection error. Only map definite pre-protocol failures.
		return nil, &sshIssue{"connection_failed"}
	}
	return connection, err
}

func (bastion *sshBastion) dial(ctx context.Context, _, _ string) (net.Conn, error) {
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	stdin, writer, err := os.Pipe()
	if err != nil {
		return nil, &sshIssue{"client_unavailable"}
	}
	reader, stdout, err := os.Pipe()
	if err != nil {
		stdin.Close()
		writer.Close()
		return nil, &sshIssue{"client_unavailable"}
	}
	defer stdin.Close()
	defer stdout.Close()
	command := exec.Command(bastion.executable, bastion.arguments()...)
	command.Dir = filepath.Dir(bastion.executable)
	command.Stdin, command.Stdout = stdin, stdout
	// Leave stderr detached; aliases, host keys, and raw OpenSSH errors
	// never cross the protocol. Only retain the user's authentication socket.
	command.Env = append([]string{"LC_ALL=C"}, bastion.environment...)
	if agent := os.Getenv("SSH_AUTH_SOCK"); filepath.IsAbs(agent) && !strings.ContainsRune(agent, 0) {
		command.Env = append(command.Env, "SSH_AUTH_SOCK="+agent)
	}
	if err := startSSHProcess(command); err != nil {
		reader.Close()
		writer.Close()
		return nil, &sshIssue{"client_unavailable"}
	}
	observation, _ := ctx.Value(sshDialKey{}).(*sshDialObservation)
	connection := &sshForwardConnection{
		reader: reader, writer: writer, command: command,
		endpoint: sshForwardAddress(bastion.endpoint), done: make(chan struct{}), observation: observation,
	}
	connection.configurePlatformStream()
	go func() {
		_ = command.Wait()
		close(connection.done)
	}()
	if err := ctx.Err(); err != nil {
		connection.Close()
		return nil, err
	}
	return connection, nil
}

type sshForwardAddress string

func (address sshForwardAddress) Network() string { return "tcp" }
func (address sshForwardAddress) String() string  { return string(address) }

type sshForwardConnection struct {
	reader, writer *os.File
	command        *exec.Cmd
	endpoint       sshForwardAddress
	done           chan struct{}
	close          sync.Once
	received       atomic.Bool
	observation    *sshDialObservation
	platformStream net.Conn
	platformPeer   net.Conn
	relays         sync.WaitGroup
}

func (connection *sshForwardConnection) Read(buffer []byte) (int, error) {
	reader := io.Reader(connection.reader)
	if connection.platformStream != nil {
		reader = connection.platformStream
	}
	count, err := reader.Read(buffer)
	if count != 0 {
		connection.received.Store(true)
	}
	if errors.Is(err, io.EOF) || errors.Is(err, io.ErrClosedPipe) {
		connection.recordInitialFailure()
	}
	return count, err
}

func (connection *sshForwardConnection) Write(buffer []byte) (int, error) {
	writer := io.Writer(connection.writer)
	if connection.platformStream != nil {
		writer = connection.platformStream
	}
	count, err := writer.Write(buffer)
	if errors.Is(err, syscall.EPIPE) || errors.Is(err, io.ErrClosedPipe) {
		connection.recordInitialFailure()
	}
	return count, err
}

func (connection *sshForwardConnection) recordInitialFailure() {
	if !connection.received.Load() && connection.observation != nil {
		connection.observation.noForward.Store(true)
	}
}

func (connection *sshForwardConnection) Close() error {
	connection.close.Do(func() {
		// Kill/reap even if forwarding stalls or the database driver closes
		// before completing its handshake. No goroutine depends on pipe I/O.
		_ = connection.command.Process.Kill()
		if connection.platformStream != nil {
			_ = connection.platformStream.Close()
			_ = connection.platformPeer.Close()
		}
		_ = connection.reader.Close()
		_ = connection.writer.Close()
		<-connection.done
		connection.relays.Wait()
	})
	return nil
}

func (connection *sshForwardConnection) LocalAddr() net.Addr  { return sshForwardAddress("ssh-forward") }
func (connection *sshForwardConnection) RemoteAddr() net.Addr { return connection.endpoint }

func (connection *sshForwardConnection) SetDeadline(deadline time.Time) error {
	return errors.Join(connection.SetReadDeadline(deadline), connection.SetWriteDeadline(deadline))
}

func (connection *sshForwardConnection) SetReadDeadline(deadline time.Time) error {
	if connection.platformStream != nil {
		return connection.platformStream.SetReadDeadline(deadline)
	}
	return connection.reader.SetReadDeadline(deadline)
}

func (connection *sshForwardConnection) SetWriteDeadline(deadline time.Time) error {
	if connection.platformStream != nil {
		return connection.platformStream.SetWriteDeadline(deadline)
	}
	return connection.writer.SetWriteDeadline(deadline)
}
