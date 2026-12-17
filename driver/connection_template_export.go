package main

import (
	"context"
	"encoding/json"
	"errors"
	"net"
	"os"
	"strings"
	"unicode"
	"unicode/utf8"
)

const (
	connectionTemplateRequestLimit = 32 << 10
	connectionTemplateSuffix       = ".dataflect-connection.json"
)

type connectionTemplate struct {
	Version     int    `json:"version"`
	Name        string `json:"name"`
	Engine      string `json:"engine"`
	Host        string `json:"host"`
	Port        int    `json:"port"`
	Database    string `json:"database"`
	User        string `json:"user"`
	Environment string `json:"environment"`
}

func exportConnectionTemplate(ctx context.Context, req request) (*transferResult, error) {
	ctx, cancel := context.WithTimeout(ctx, operationTimeout(req.Operation))
	defer cancel()
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	template := req.ConnectionTemplate
	if template == nil || !template.valid() {
		return nil, errors.New("Invalid version 1 PostgreSQL or MySQL connection template.")
	}
	path, err := workspaceOutputPath(req.Transfer.Path, connectionTemplateSuffix)
	if err != nil {
		return nil, err
	}
	if err := publishExport(ctx, path, func(file *os.File) error {
		encoder := json.NewEncoder(file)
		encoder.SetEscapeHTML(false)
		return encoder.Encode(template)
	}); err != nil {
		return nil, err
	}
	return &transferResult{}, nil
}

func (template *connectionTemplate) valid() bool {
	if template.Version != 1 || template.Engine != "postgres" && template.Engine != "mysql" || template.Port < 1 || template.Port > 65535 {
		return false
	}
	switch template.Environment {
	case "development", "staging", "production", "unclassified":
	default:
		return false
	}
	host := template.Host
	if host == "" || len(host) > 255 || !utf8.ValidString(host) || strings.ContainsAny(host, ",/\\[]%@?#") ||
		strings.Contains(host, ":") && net.ParseIP(host) == nil ||
		strings.ContainsFunc(host, func(char rune) bool { return unicode.IsSpace(char) || unicode.IsControl(char) }) {
		return false
	}
	return validConnectionTemplateText(template.Name, 80) && validConnectionTemplateText(template.Database, 256) && validConnectionTemplateText(template.User, 256)
}

func validConnectionTemplateText(value string, limit int) bool {
	return utf8.ValidString(value) && strings.TrimSpace(value) != "" && utf8.RuneCountInString(value) <= limit && !strings.ContainsFunc(value, unicode.IsControl)
}
