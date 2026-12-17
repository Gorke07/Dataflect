# Managed database audit delivery

Codeyard can require a remote audit receipt before it starts a reviewed server write. The collector is a separate service. The database write policy still decides which operations and environments may be written.

## Collector setup

Build the collector from the driver module with Go.

```sh
cd extensions/database/driver
go build -trimpath -mod=readonly -o codeyard-audit-receiver ./cmd/codeyard-audit-receiver
```

Run the collector as a dedicated account. Create its SQLite parent directory in advance with private access for that account. On Unix it must have no group or other permission bits. Keep the configuration and key private. Supply a server certificate chain whose subject alternative name matches the client URL.

```json
{
  "version": 1,
  "listen": "192.0.2.10:9443",
  "database": "/var/lib/codeyard-audit/audit.sqlite",
  "tls_certificate": "/etc/codeyard-audit/server.pem",
  "tls_private_key": "/etc/codeyard-audit/server-key.pem",
  "installations": [
    {
      "id": "<32 lowercase hex characters>",
      "token_sha256": "<64 lowercase hex characters>"
    }
  ]
}
```

Give each installation a unique random 16-byte hexadecimal ID and a unique random 32-byte hexadecimal token. Hash the 64 ASCII token characters with SHA-256 for `token_sha256`. Start the receiver with `codeyard-audit-receiver --config /absolute/path/to/config.json`. It serves HTTPS directly. The SQLite database holds accepted events and survives process restarts. Capture a verified backup and test a restore before relying on the collector.

## Rotate or revoke an installation token

On Unix, replace the receiver configuration file atomically and send `SIGHUP` to the running receiver. Check its log for `audit receiver credentials reloaded`. This operation accepts installation and token changes. Changes to the listen address, ledger path or TLS file paths require a restart. A rejected reload leaves the active credentials in effect. At startup and reload, the file and its containing directory must belong to root or the service user. Group and other users must lack write permission.

1. Generate a new token. In the existing installation entry, keep `token_sha256` and add the new digest as `next_token_sha256`. Reload the receiver. It accepts both tokens for that installation during the rollout.
2. Replace the token in the client's OS credential entry. Keep the existing installation ID and credential account. Confirm delivery with the new token before removing the old token.
3. Promote the new digest to `token_sha256`, remove `next_token_sha256`, and reload again. The old token now receives HTTP 401. A token must be unique across active installations, including staged tokens.

To revoke an installation's access, remove its entry and reload. Use an explicit empty `installations` array to revoke all installations. Accepted events remain available for verification and backups. Requests using a revoked token are rejected before they can make further ledger changes. On Windows, apply credential changes through a controlled receiver restart.

The [disposable acceptance fixture](testing.md#managed-database-audit-acceptance) runs two native Codeyard test installations against one live HTTPS collector and a temporary PostgreSQL server. Each installation has its own process, local state and collector credential. The first makes three authorized writes and contributes eight audit events. After it is revoked, the second reopens its local history and confirms a second PostgreSQL write, advancing its chain from sequence 2 to 4. PostgreSQL logs independently confirm all five writes. The collector rejects credentials presented for the other installation. A version 3 checkpoint and verified backup preserve all 12 events across both histories.

## Verify the deployed pilot

Run the checks on two managed devices with separate installation IDs. Use the installed application and [each intended user's OS credential](#deploy-and-verify-the-public-document). Reserve a disposable PostgreSQL table with one sentinel row per device and a collector dedicated to the pilot. Use a different sentinel value for each attempted write so that an independent row read can distinguish the attempts.

Identify the release candidate on each device before running the drill. Run the identity capture with the installed app and its companion, the source revision from the signed package verification, and a distinct opaque alias such as `pilot-a` or `pilot-b`. The capture queries both executables and records their SHA-256 digests. Write each result to a new file in private pilot storage.

```sh
python3 -I -B scripts/capture-database-pilot-device.py \
  --app "$installed_app" --driver "$installed_companion" \
  --device "$pilot_alias" --revision "$candidate_sha" > "$private_receipt"
```

On Windows, run the same Python script with the installed `Codeyard.exe` and `codeyard-database-driver.exe`.
Pass both receipt paths to the signed release verifier before proceeding. Two devices on the same platform can use the same platform's signed package evidence. Keep the aliases mapped to the intended users and installation IDs in private pilot storage. [Verify signed release evidence](releasing.md)

Before the write drill, connect to the disposable database and read the sentinel with the approved TLS identity. In separate temporary profiles, test a wrong server name and an unrelated CA. Each connection should fail. Reconnect using the original profile. For a pilot using SSH, test a separate alias or per-process OpenSSH configuration with an unknown or outdated host key for the disposable bastion. Confirm refusal, then use the trusted alias and stop the disposable bastion during a read. Confirm a connection failure and a successful fresh read after restoring the bastion. Leave shared SSH configuration, trust stores and production profiles untouched. [Native database TLS and SSH acceptance](testing.md#native-database-tls-and-ssh-acceptance)

Check the installed app and companion with `--check-database-write-policy` in the enrolled user's environment with `CODEYARD_DATABASE_POLICY` unset. Confirm that both report `managed`. For the policy drill, authorize two disposable database endpoints with different database names. Review a write on the first, then use the current policy SHA-256 to replace the policy and remove only that endpoint. Attempt the pending write and read the unchanged sentinel over verified TLS. Review and apply a fresh write on the second endpoint. Confirm the final rows and one dispatch on the second endpoint through an independent PostgreSQL connection and server log. Conduct the audit drill with its approved writable pilot profile. [Managed database write policy](database-policy.md#managed-database-write-policy)

Prepare one private JSON credential document for the three HTTPS probes. Use version `1`,
an `active` object with `installation` and `token`, and a `revoked` object with the other
`installation` and a `tokens` list of every credential used by that installation during
the drill. Include one or two distinct revoked tokens. IDs and tokens use lowercase hex
with 32 and 64 characters respectively. Keep that document accessible only to the operator.
Use the same document for each phase and pass it on standard input. Keep it out of the
receipts and shared reports.

For each running receiver, set `phase` to `live`, `restored`, or `compacted`, and
set `receiver_origin` to that receiver's HTTPS origin. Use the receiver's CA PEM when
its certificate requires a custom trust root. Save the result to a new private file
for that phase. The capture checks the authenticated active head and requires HTTP 401
for each supplied revoked token. It reports installation IDs and statuses without credentials.

```sh
(
  umask 077
  set -C
  python3 -I -B scripts/capture-database-pilot-heads.py \
    --phase "$phase" --origin "$receiver_origin" --ca-file "$receiver_ca" \
    < "$private_credentials" > "/independent/private/pilot-$phase-probe.json"
)
```

1. From each user's session, run `codeyard --check-database-audit-enrollment` and record `verified`. Start each installed app in turn with Database Manager enabled. Use the collector's [status report](#view-installation-activity) to match each session to the fresh heartbeat for a different installation. Keep the device-to-installation mapping private and use aliases in shared reports.
2. Confirm a reviewed write from each device. Read both sentinel rows independently and record the collector's receipts. During a controlled collector stop, confirm that a reviewed write is blocked before dispatch and the corresponding row remains unchanged. Restart the collector, open **Write audit history…** to retry delivery, and verify that no delivery is pending. Reopen history with no intervening writes and confirm the collector sequences stay unchanged. Run the disposable audit acceptance fixture for deterministic loss of the collector's committed Started and Applied replies. It checks that the blocked SQL is never dispatched, the committed SQL runs once, and retransmission adds no duplicate events. Capture and retain a verified pilot backup. Export its version 3 checkpoint to independent storage and record both heads before revocation. [Managed database audit acceptance](testing.md#managed-database-audit-acceptance) · [Capture a verified backup](#capture-a-verified-backup)
3. Revoke the first installation and confirm that the collector accepted the change. Its enrollment check should return `collector_unverified` and its reviewed write should leave its sentinel unchanged. The second device should still report `verified` and complete another reviewed write. After its terminal receipt is delivered, capture the `live` HTTPS probe before stopping the collector. For one reviewed write with no other activity, the active head's sequence should be two higher than the earlier checkpoint. Check both rows independently, and use the database statement log to confirm the blocked write was never dispatched. [Revoke an installation](#rotate-or-revoke-an-installation-token)
4. Stop the collector cleanly. Verify the source ledger against the earlier checkpoint and export its current heads to a new file in independent storage, before taking the final backup. Compare the revoked device's complete head to its earlier checkpoint and the active device's complete head to the saved HTTPS receipt. Compare the version, installation, sequence and digest in each head.

   ```sh
   codeyard-audit-receiver --config /absolute/path/to/config.json --verify \
     --checkpoints /independent/private/pilot-before.json \
     --export-checkpoints /independent/private/pilot-after.json
   ```

5. Capture the final backup against `pilot-after.json`. Restore both backups in isolation. Verify the final restore against `pilot-after.json` and export its version 3 checkpoint to a new file. The two checkpoint documents must contain identical heads, receipt-time digests and operation digests. The earlier restore must pass against `pilot-before.json` and fail against `pilot-after.json`. Keep the enrollment verdicts, redacted database observations, private live receipt and restore results with the independent checkpoints. [Compare a restore against independent checkpoints](#compare-a-restore-against-independent-checkpoints)

   Start a disposable HTTPS receiver on a copy of the verified final restore. Give it a separate loopback listener, its own ledger file and the current credential configuration from after revocation. Use a TLS name and CA trusted by the test clients. Capture the `restored` probe against this receiver, then stop it.

6. On an offline copy of the final pilot backup, run `--retention-plan` against `pilot-after.json` with an approved cutoff covering at least one completed pilot operation. Keep the plan and its exact `eligible_checkpoint` in independent storage. Run `--compact-ledger` to a new file using that approved checkpoint and the same cutoff. Check that the reported `erased_events` equals the plan's `eligible_events`. With the expiry checkpoint configured, verify the new file against the full `pilot-after.json` checkpoint and export its full version 3 checkpoint. Keep the original pilot ledger and backup separate from this rehearsal. [Review event retention](#review-event-retention) · [Expire event bodies in a new ledger copy](#expire-event-bodies-in-a-new-ledger-copy)

   ```sh
   codeyard-audit-receiver --config /absolute/path/to/compacted-config.json --verify \
     --checkpoints /independent/private/pilot-after.json \
     --export-checkpoints /independent/private/pilot-compacted.json
   ```

   Start the disposable HTTPS receiver on the compacted file with the approved `expiry_checkpoint` and current credentials. Capture the `compacted` probe against it. Stop it, then attempt to start it on a separate pre-expiry copy with the same approval. Startup must fail before serving requests. Record the outcome and compare the original backup and checkpoint digests before and after the rehearsal.

From the checked-out candidate, compare the three captured HTTPS probes and all four full checkpoints with the offline history verifier.

```sh
python3 -I -B scripts/verify-database-pilot-history.py \
  --before /independent/private/pilot-before.json \
  --after /independent/private/pilot-after.json \
  --restored /independent/private/pilot-restored.json \
  --compacted /independent/private/pilot-compacted.json \
  --live-probe /independent/private/pilot-live-probe.json \
  --restored-probe /independent/private/pilot-restored-probe.json \
  --compacted-probe /independent/private/pilot-compacted-probe.json
```

The `history_and_revocation` verdict checks that the revoked installation's head and both metadata commitments stayed unchanged and that the active sequence increased by two. It also checks that the restored and compacted checkpoints match the final checkpoint, all three HTTPS probes report its active head, and each phase recorded HTTP 401 for the same number of credentials for the revoked installation. Run each probe against its actual receiver and keep the original files in independent private storage. Keep the signed package identity, enrollment outcomes and independent PostgreSQL observations with the verdict.

## View installation activity

Codeyard sends an authenticated heartbeat shortly after startup and about once a minute while the Database Manager module is enabled and device-managed audit delivery is configured. It sends an empty request and the collector records its own time. The heartbeat leaves audit events, receipt sequences and the local delivery queue unchanged.

```sh
codeyard-audit-receiver --config /absolute/path/to/config.json --status
codeyard-audit-receiver --config /absolute/path/to/config.json --status --stale-after 10m
```

Run this local command with read access to the collector configuration and SQLite storage. It works while the collector is running. The JSON report lists configured installations in ID order and shows their latest audit sequence. `never_seen` means the ledger has no heartbeat for the installation. `online` means a heartbeat arrived within the threshold. `stale` means the last heartbeat is older than the threshold or later than the current receiver clock. `last_seen_ms`, when present, is the collector's UTC timestamp in milliseconds since the Unix epoch. The default threshold is five minutes. `--stale-after` accepts durations from one second through 24 hours.

A heartbeat confirms contact with the receiver. Each managed write still requires its own audit receipt. The status command uses the installation list on disk. After a configuration change, confirm the reload before using the report as the active inventory.

Stop earlier receivers that share the ledger before starting the upgraded receiver. It advances the ledger to schema version 3 at startup. Heartbeats and receipt times are stored separately from event payloads. The current verifier and fleet status command accept the prior unversioned and version 2 ledgers as well as version 3. Each new accepted event records the receiver's UTC time in the same transaction. Retries preserve the original time. Earlier events retain an unknown receipt time.

## Capture a verified backup

Run this command against either a running or a stopped collector. The backup includes all committed events and heartbeat records visible in one SQLite snapshot, including committed changes in the live write-ahead log.

```sh
codeyard-audit-receiver --config /absolute/path/to/config.json \
  --backup-ledger /backup/private/audit-001.sqlite \
  --checkpoints /independent/private/audit-checkpoints-000.json
```

Omit `--checkpoints` for the first backup if there is no independent checkpoint yet. The command validates SQLite integrity, the complete ledger’s event chains and any supplied checkpoint before publishing the file. It reports verification counts in JSON. The output is a standalone SQLite file with no journal sidecars. The destination must be a new absolute path in an existing private directory on a filesystem that supports hard links. On Unix, the output file has mode `0600`. On Windows, restrict the directory with operating-system ACLs.

The backup leaves source data unchanged. SQLite uses its normal read locks on a live collector. Set aside enough free disk space for the full copied ledger and allow for WAL growth while its snapshot is being read. The command responds to Ctrl+C and SIGTERM and has a 30-minute time limit before publication. A backup that fails validation is never published.

Keep the backup outside the collector’s storage and verify a disposable restore against the independent checkpoints. To record new checkpoints, point a separate config at the published backup and run `--verify --export-checkpoints`, keeping the checkpoint file in independent storage. If testing receipt replay on a disposable receiver, work from another copy and use an isolated listen address. The live ledger is append-only. Backup creation leaves the event history in place.

## Review event retention

Use an independently stored checkpoint exported from a trusted, verified copy. The report accepts checkpoint version 2 or 3. Keep the checkpoint and the live ledger in separate private directory trees. Choose a cutoff aligned to whole milliseconds, with an explicit UTC offset and a value no later than the current receiver time.

```sh
codeyard-audit-receiver --config /absolute/path/to/config.json \
  --retention-plan --before 2026-01-01T00:00:00.000Z \
  --checkpoints /independent/private/audit-checkpoints.json
```

The command reads a single SQLite snapshot, including committed WAL frames. Before reporting, it verifies the event chain and the receipt times through each checkpointed sequence. Changed or missing receipt times within that history cause verification to fail. A checkpoint may be older than the latest accepted receipt. Its sequence limits the reviewed history for that installation. Installations absent from the checkpoint are outside the plan.

The report lists each checkpoint as `witness` and gives the last eligible receipt as `frontier`. A `null` frontier means no closed prefix is eligible. The scan starts at sequence 1 and stops at the first event with an unknown receipt time, an event received at or after the cutoff, or the end of the witnessed history. The reported prefix ends where every started operation also has a result in that prefix. Counts include eligible installations, events and completed operations.

When at least one prefix is eligible, the report includes an `eligible_checkpoint` with version 3 commitments at those exact boundaries. Its event digests, receipt times and operation metadata come from the same snapshot as the cutoff checks. It can be saved separately and compared like any other checkpoint. The report leaves ledger records unchanged. SQLite may initialize empty WAL and shared-memory files to coordinate reads of a stopped ledger.

## Expire event bodies in a new ledger copy

Plan retention on a version 3 or 4 ledger with the cutoff you intend to apply. For version 4, the source configuration must include its current `expiry_checkpoint`. Save only the approved `eligible_checkpoint` object as a new private JSON file in independent storage, outside both ledger directory trees. Keep the latest full-history checkpoint separately to guard against restoring a shorter chain.

Stop the receiver cleanly and leave it stopped through compaction and cutover. Use a new destination file in an existing private directory separate from the source. The destination filesystem must support hard links.

```sh
codeyard-audit-receiver --config /absolute/path/to/source-config.json \
  --compact-ledger /receiver/new-private/compacted.sqlite \
  --before 2026-01-01T00:00:00.000Z \
  --checkpoints /independent/private/approved-expiry.json
```

The command verifies the source chain and timestamps and checks the exact approved boundary for each installation inside the same read snapshot. It writes a new schema version 4 file. The new file omits approved event bodies and retains sequence numbers, digests, operation identifiers and phases, receipt times and heartbeats. These fields preserve exact receipt replay and prevent operation ID reuse. The report gives the total event count and how many additional event bodies were removed. Total counts include rows whose bodies expired. After the first cut, retention checks begin after the current frontier. The new approval preserves every earlier frontier, including installations missing from the history checkpoint used for planning. The plan omits `eligible_checkpoint` when no additional closed prefix qualifies.

For cutover, set `database` to the new file and `expiry_checkpoint` to the absolute path of the independently stored approval. Verify the stopped candidate using this configuration and the latest full-history checkpoint before starting it.

```sh
codeyard-audit-receiver --config /absolute/path/to/compacted-config.json --verify \
  --checkpoints /independent/private/latest-history.json
```

The configured expiry checkpoint authenticates the exact boundaries. The optional history checkpoint authenticates later events. Preserve both separately during backups and restores. With `expiry_checkpoint` configured, a pre-expiry ledger is refused even if its event sequence still matches. The expiry checkpoint path is fixed until receiver restart. Use `--backup-ledger` with the compacted configuration for standalone backups.

The original file and older backups may still contain original bodies. Retire unmanaged copies according to your storage policy after validating cutover and a compacted backup restore. Managed vault rotation follows the rules below.

## Rotate verified backups

Use an existing private directory reserved for managed snapshots. Keep the live ledger, snapshot vault and independent checkpoint in separate directory trees. Export a checkpoint from a verified ledger before the first rotation.

```sh
codeyard-audit-receiver --config /absolute/path/to/config.json \
  --rotate-ledger-backups /backup/private/audit-vault \
  --keep-backups 7 \
  --checkpoints /independent/private/audit-checkpoints.json
```

Run this command on the backup schedule you want. `--keep-backups` accepts 2 through 32 snapshots. An empty vault starts with one. Each rotation captures a fresh backup and verifies it against the independent history checkpoint. For version 4, use the source configuration with its current `expiry_checkpoint` and keep that file outside the vault. Rotation verifies every managed snapshot and checks that the fresh copy contains its original event history, receipt times and operation metadata. An unfamiliar, modified or divergent vault entry stops removal. The live ledger and checkpoints are read-only inputs.

Each managed snapshot contains `ledger.sqlite` and `receipt.json`, which records the snapshot digest. The version 1 JSON report lists the fresh `backup`, the verified `kept` snapshots restorable under the current expiry checkpoint, and the `removed` directories. The optional `previous` list shows older verified snapshots with a different expiry frontier. Rotation keeps these previous snapshots until the vault has the requested number of current snapshots. It then removes verified previous snapshots and excess current snapshots. If an existing snapshot has an expiry frontier ahead of the configured source, rotation refuses to publish a new copy. For other failures, a nonzero exit can follow successful publication of a fresh backup. In that case, retain the report and inspect the vault before retrying.

## Verify a ledger

Use a stopped collector or an offline, checkpointed SQLite backup. Stop a running collector with SIGTERM or SIGINT and wait for it to exit before verifying its live ledger.

```sh
codeyard-audit-receiver --config /absolute/path/to/config.json --verify
```

The command opens the ledger read-only and returns JSON counts for installations, events, starts and terminal events. It checks the SQLite schema, canonical event bytes, contiguous per-installation sequence numbers, linked event digests and the pairing of starts with terminal events. The receiver also validates the schema at startup before serving requests. An unfinished start is valid evidence of an interrupted operation. An invalid ledger produces a nonzero exit status. A nonempty WAL or rollback journal also causes verification to fail. If SQLite recovery is needed, recover and checkpoint a separate writable copy, then verify that copy.

## Compare a restore against independent checkpoints

After the receiver has accepted events, verify the known-good ledger and export its latest checkpoint for every installation with events.

```sh
codeyard-audit-receiver --config /absolute/path/to/config.json --verify \
  --export-checkpoints /independent/private/audit-checkpoints-001.json
```

Store the checkpoint file independently of the collector and its database backups, in storage whose write access is controlled by the backup administrator. New exports use version 3. The file contains installation IDs, event sequence numbers and digests, plus SHA-256 commitments to receipt times and operation metadata. The receipt-time commitment includes unknown times, and the operation commitment binds operation IDs and start or result phases to the event digests. The export requires a new path in an existing private directory on a filesystem that supports hard links. On Unix the file is created with mode `0600` inside a directory closed to group and other access.

Point the config at the stopped restore candidate and compare it against the most recent independently held checkpoints.

```sh
codeyard-audit-receiver --config /absolute/path/to/restore-config.json --verify \
  --checkpoints /independent/private/audit-checkpoints-001.json
```

Each checkpoint must match its original event at the recorded sequence. Version 2 also verifies the receipt-time history up to that sequence. Version 3 verifies the operation metadata as well. A verified extension may contain later events or new installations. A missing installation, a shorter chain or a mismatch with a supplied commitment fails verification. Add `--export-checkpoints /independent/private/audit-checkpoints-002.json` to publish an updated set after a successful comparison. An empty checkpoint set is rejected. A set can hold up to 2,048 installations.

Existing version 1 and 2 checkpoints remain readable for restores and backup operations. To upgrade, export from a trusted ledger copy and supply the old checkpoint for comparison. Receipt times are first established for an independent operator at the first export that covers them. Unknown legacy times remain unknown. Use version 2 or 3 for retention review.

The comparison covers records through the supplied checkpoints. Preserve the independently managed checkpoint files across restores to detect rollback through the recorded sequences.

## Client enrollment

Create the following file in the same system directory as the [managed database write policy](database-policy.md#managed-database-write-policy).

| Platform | File |
| --- | --- |
| macOS | `/Library/Application Support/Codeyard/database-audit-delivery.json` |
| Windows | `%ProgramData%\Codeyard\database-audit-delivery.json` |
| Linux | `/etc/codeyard/database-audit-delivery.json` |

```json
{
  "version": 1,
  "url": "https://audit.example.org:9443",
  "installation": "<32 lowercase hex characters>",
  "credential": "database-audit-device",
  "ca_pem": "<PEM-encoded collector CA>"
}
```

Give system administrators ownership and exclusive write access to the file and its directory. Use ordinary directories and regular files. Codeyard validates the system path and applies the CA in this file to the configured origin. The URL takes a DNS hostname and an optional port.
Use one to sixteen public PEM certificates in `ca_pem`. Keep the collector's private key on the collector.

### Deploy and verify the public document

Validate a staged document with the installed Codeyard binary. This uses the application’s parser and only reads standard input.

```sh
codeyard --check-database-audit-enrollment --validate-stdin < public-enrollment.json
```

On macOS, run the installer through an administrator or device management session with trusted Python 3.9 or later. Add `--replace` to update the same installation and collector origin.

```sh
python3 -I scripts/install-macos-database-audit.py --check < public-enrollment.json
python3 -I scripts/install-macos-database-audit.py --install < public-enrollment.json
```

On Windows, run the installer from elevated PowerShell 7.2 or later. Add `-Replace` for the same installation and collector origin. The `-ValidateOnly` switch can run before deployment.

```powershell
pwsh -NoProfile -File scripts/install-windows-database-audit-enrollment.ps1 -InputPath .\public-enrollment.json -ValidateOnly
pwsh -NoProfile -File scripts/install-windows-database-audit-enrollment.ps1 -InputPath .\public-enrollment.json
```

Both installers accept the public document with its CA bundle and publish to the fixed machine path. Provision the credential separately for the user who runs Codeyard.

Use the installation ID as the credential account and the token as its secret. Provision it for the user who runs Codeyard. With the example credential name above, the service is `codeyard-database-audit-delivery-v1:database-audit-device`.

| Platform | OS credential entry |
| --- | --- |
| macOS | Internet password with the service as its server and the installation ID as its account |
| Windows | Generic Credential with target `zed:url=` followed by the service and with the installation ID as its username |
| Linux | Unlocked default Secret Service collection, with `url` set to the service and `username` set to the installation ID |

Use a private administrative entry method for the token. The machine file carries the trust roots and identifiers.

After installing the public document and credential, run `codeyard --check-database-audit-enrollment` from the target user’s session. Both CLI forms return a version 1 JSON object with a `status` field. Reports omit the token and device identifiers.

| Status | Meaning |
| --- | --- |
| `configuration_valid` | The public document passed offline validation. |
| `verified` | Codeyard read the protected machine document and the user’s credential, then verified the collector’s reply over HTTPS. |
| `not_configured` | The machine document is absent. |
| `configuration_invalid` | The document, trust roots or machine path permissions failed validation. |
| `credential_unavailable` | The credential cannot be read noninteractively or its account or token format is invalid. |
| `collector_unverified` | Codeyard could not verify the collector reply. Check reachability, the CA, and whether the token is active. |

Exit status `0` indicates `verified` or `configuration_valid`, `1` indicates a failed check, and `2` indicates invalid arguments. The live check reads the collector head. It leaves the local audit queue, delivery checkpoint and heartbeat unchanged. A reviewed write still verifies the delivery stream independently.

## Write and outage behavior

Managed reviewed server writes require a durable `Started` receipt before execution. The client also saves and attempts to deliver the terminal event. When delivery fails after execution, the database outcome remains visible and the terminal record stays in the local queue. Opening database write audit history retries outstanding delivery and shows its status. Later writes also retry before execution.

A collector accepts an exact retransmission of a stored event and returns its original receipt. Codeyard verifies the collector checkpoint against the local checkpoint and pending events. Replacing an enrolled journal with stale local state or establishing a different collector origin requires investigation before further writes. Keep the enrolled client's local audit state alongside its matching collector database during recovery.

Remote audit records contain an installation ID, operation ID, timestamp, database engine family, environment, operation and outcome. MySQL and MariaDB share the `mysql` family identifier. Records omit endpoints, endpoint fingerprints, SQL, credentials and row contents. The current scope is Codeyard's reviewed server write entry points. Database permissions remain the enforcement point for independent database clients. The receiver retains event chains and can remove approved event bodies. [Managed expiry](#expire-event-bodies-in-a-new-ledger-copy)
