# Managed database write policy

Administrators can deploy a device-wide policy for PostgreSQL, MySQL, and
MariaDB. Place `database-policy.json` in the Codeyard directory for the
platform. Give ordinary app users read access and reserve modification of
the file and its directory for administrators. Codeyard and the companion
verify the ownership and write permissions of the machine policy path. A
redirected or untrusted machine path blocks server writes.

| Platform | Device policy |
| --- | --- |
| macOS | `/Library/Application Support/Codeyard/database-policy.json` |
| Linux | `/etc/codeyard/database-policy.json` |
| Windows | `%ProgramData%\Codeyard\database-policy.json` |

This example allows reviewed writes on saved Development connections.

```json
{
  "version": 1,
  "allowed_write_environments": ["development"]
}
```

List `development` or `staging`, or use an empty list for read-only server
access. The policy restricts the environment selected on the saved profile.
The server account's own privileges continue to apply. Production and
unclassified profiles are read-only. This policy applies to server
connections. Local SQLite uses its existing write controls.

`CODEYARD_DATABASE_POLICY` can point to an additional absolute policy file.
Writes require permission from both files when both are configured. With
neither file configured, the local environment rules apply. An invalid or
unreadable policy, including a missing explicitly selected supplemental
file, blocks writes. Reading remains available.

Use version 2 to classify endpoints centrally. It keeps the environment
allowlist and adds a required list of endpoints.

```json
{
  "version": 2,
  "allowed_write_environments": ["development"],
  "endpoints": [
    {
      "engine": "postgres",
      "host": "db.internal",
      "port": 5432,
      "database": "orders_dev",
      "ssh_bastion": "engineering-bastion",
      "environment": "development"
    },
    {
      "engine": "mysql",
      "host": "orders.prod.example",
      "port": 3306,
      "database": "orders",
      "environment": "production"
    }
  ]
}
```

Use `mysql` for MySQL and MariaDB. Omit `ssh_bastion` for a direct
connection. The rules match engine, host, port, database name, and SSH
alias across all usernames. DNS hostnames match without regard to case.
The database name and SSH alias match exactly.

The active policy must allow the environment, every V2 file must list the
endpoint, and each classification must agree with the saved profile’s
environment for writes. Unlisted or conflicting endpoints are read-only,
as are Production and Unclassified endpoints. An empty endpoint list makes
all server endpoints read-only. Each file accepts up to 64 endpoint rules
and 16 KiB. V1 files continue to restrict environments without classifying
individual endpoints.

Provide database privileges and TLS trust for each endpoint. In V2, the
companion checks whether reviewed changes could affect objects outside the
approved scope. Oracle MySQL deletes require a lock that fences incoming
foreign-key definitions and global InnoDB metadata that shows no inbound
foreign keys. MariaDB deletes on V2-classified endpoints are blocked because
incoming definitions can change while the target is locked. Data changes
with unverifiable side effects are refused.

## Validate and deploy a write policy

Use the installed application and its companion to validate the same bytes
before deployment. These commands parse stdin without opening a window or
contacting a database.

```sh
codeyard --check-database-write-policy --validate-stdin < database-policy.json
codeyard-database-driver --check-database-write-policy --validate-stdin < database-policy.json
```

On macOS, provision the verified companion from the same Codeyard release at
`/Library/Application Support/Codeyard/AdminTools/codeyard-database-driver`.
The directory and executable must be owned by root. Only root may have
write access to them.
The installer checks the helper with `codesign --verify --strict` and uses it
to validate the policy before publishing it. Run the installer with trusted
Python in isolated mode. Use `--policy --check` to validate through the same
provisioned helper before installation.

```sh
sudo python3 -I scripts/install-macos-database-audit.py --policy --install < database-policy.json
```

To replace a different policy on macOS, record the SHA-256 of the installed
file and pass it with `--replace --expected-sha256 <sha256>`.

On Windows, use a device management tool or an elevated PowerShell 7.2 session.
Provision the Authenticode-signed companion from the same Codeyard release at
`%ProgramData%\Codeyard\AdminTools\codeyard-database-driver.exe`. SYSTEM or
the built-in Administrators group must own the Codeyard directory, the
`AdminTools` directory, and the executable. Reserve write access for these
principals and allow standard users to read the published policy. Run the
installer and its side-by-side `verify-windows-authenticode.ps1` from a trusted
checkout of the same release. Supply the exact code signing certificate
subject from your trusted release configuration as `$publisher`.

```powershell
$policy = (Resolve-Path -LiteralPath .\database-policy.json).Path
$publisher = '<expected Codeyard certificate subject>'
.\scripts\install-windows-database-audit-enrollment.ps1 -Policy -InputPath $policy -ExpectedPublisher $publisher -ValidateOnly
.\scripts\install-windows-database-audit-enrollment.ps1 -Policy -InputPath $policy -ExpectedPublisher $publisher
```

Use `-Replace -ExpectedSha256 <sha256>` on Windows to replace a different
policy. Both installers keep identical bytes in place. They check the digest
while holding the installation lock and publish replacements atomically.
On Linux, provision the validated file in the protected machine directory above.

After deployment, run both checks again without `--validate-stdin` from the
target user's session. Each reports a version 1 JSON status. Confirm that
both report `managed` and verify the expected target and environment in
Codeyard before allowing writes.

| Status | Meaning |
| --- | --- |
| `policy_valid` | The supplied document passed offline validation. |
| `managed` | The machine policy, a configured supplemental policy, or both passed the runtime checks. |
| `not_configured` | Neither policy source is present. The local environment rules apply. |
| `policy_invalid` | The document, permissions or a required supplemental path failed validation. Writes are blocked. |

The first three statuses have exit code `0`. Invalid policy returns `1`,
and invalid command arguments return `2`. Reports contain no endpoints
or secrets. The policy check complements the
[audit enrollment check](database-audit-delivery.md#deploy-and-verify-the-public-document).

This page used to be a section of [settings.md](settings.md); that file is generated from the code, so a hand-written section there is lost on the next refresh.
