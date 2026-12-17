package main

import (
	"bytes"
	"io"
	"strings"
	"testing"
)

type protocolReader func([]byte) (int, error)

func (read protocolReader) Read(data []byte) (int, error) {
	return read(data)
}

func TestNativeProtocolCapabilitiesNeverReadsStdin(t *testing.T) {
	var output bytes.Buffer
	input := protocolReader(func([]byte) (int, error) {
		t.Fatal("capabilities tried to read stdin")
		return 0, io.EOF
	})
	if status := runDriver([]string{"--capabilities"}, input, &output); status != 0 {
		t.Fatalf("capabilities exited %d", status)
	}
	if output.String() != "{\"component\":\"dataflect-database-driver\",\"native_protocol\":32}\n" {
		t.Fatalf("unexpected capabilities: %q", output.String())
	}
}

func TestNativeProtocolRejectsMalformedInvocationBeforeIO(t *testing.T) {
	input := protocolReader(func([]byte) (int, error) {
		t.Fatal("malformed invocation tried to read stdin")
		return 0, io.EOF
	})
	for _, args := range [][]string{
		{"--capabilities", "query"},
		{"--capabilities=1"},
		{"--native-protocol=31", "query"},
		{"--native-protocol", "32", "query"},
		{"--native-protocol=032", "query"},
		{"--native-protocol=32"},
		{"--native-protocol=32", "query", "extra"},
		{"--native-protocol=32", "--capabilities"},
		{"--native-protocol=32", ""},
		{"--native-protocol=32", "query\napply"},
	} {
		var output bytes.Buffer
		if status := runDriver(args, input, &output); status == 0 || output.Len() != 0 {
			t.Errorf("%q produced status %d, stdout %q", args, status, output.String())
		}
	}
}

func TestNativeProtocolPreamblePrecedesStdinAcrossTransports(t *testing.T) {
	const preamble = "dataflect-database-driver native-protocol=32\n"
	for _, operation := range []string{"query", "relation-structure", "object-relationships", nativeExportCSV, nativePostgresBackup, nativeMySQLRestoreCLI, nativeMigrationReview, nativeMigrationApply, nativeDataScanOperation, nativeDataProbeOperation, nativeQueryScriptOperation, nativeSQLWriteReview, nativeSQLWriteApply, sqlServerEditReview, sqlServerEditApply} {
		t.Run(operation, func(t *testing.T) {
			var output bytes.Buffer
			read := false
			input := protocolReader(func([]byte) (int, error) {
				if !read && output.String() != preamble {
					t.Fatalf("first read preceded preamble: %q", output.String())
				}
				read = true
				return 0, io.EOF
			})
			runDriver([]string{"--native-protocol=32", operation}, input, &output)
			if !read {
				t.Fatal("operation did not read stdin")
			}
		})
	}
}

func TestNativeProtocolPreservesLegacyJSONBody(t *testing.T) {
	var legacy, native bytes.Buffer
	request := `{"operation":"query","source":{"engine":"sqlite"}}`
	if status := runDriver([]string{"query"}, strings.NewReader(request), &legacy); status != 0 {
		t.Fatalf("legacy invocation exited %d", status)
	}
	if status := runDriver([]string{"--native-protocol=32", "query"}, strings.NewReader(request), &native); status != 0 {
		t.Fatalf("native invocation exited %d", status)
	}
	if !bytes.Equal(native.Bytes(), append([]byte("dataflect-database-driver native-protocol=32\n"), legacy.Bytes()...)) {
		t.Fatalf("native invocation changed response body: legacy %q, native %q", legacy.String(), native.String())
	}
}
