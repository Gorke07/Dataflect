package main

import "io"

const databaseWritePolicyDiagnostic = "--check-database-write-policy"

func runDatabaseWritePolicyDiagnostic(args []string, input io.Reader, output io.Writer, load func() (databasePolicy, error)) int {
	if len(args) == 0 || args[0] != databaseWritePolicyDiagnostic || len(args) > 2 || len(args) == 2 && args[1] != "--validate-stdin" {
		return 2
	}
	status := "policy_valid"
	var err error
	if len(args) == 2 {
		var data []byte
		data, err = io.ReadAll(io.LimitReader(input, databasePolicyLimit+1))
		if err == nil {
			_, err = decodeDatabasePolicy(data)
		}
	} else {
		var policy databasePolicy
		policy, err = load()
		status = "not_configured"
		if policy.managed {
			status = "managed"
		}
	}
	code := 0
	if err != nil {
		status = "policy_invalid"
		code = 1
	}
	if err := writeDriverHeader(output, "{\"version\":1,\"status\":\""+status+"\"}\n"); err != nil {
		return 1
	}
	return code
}
