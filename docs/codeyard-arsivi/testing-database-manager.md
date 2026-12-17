## Database Manager preview

To inspect the real window, run the sample workspace with a paired Codeyard package on macOS or Linux.
Use the executable next to `codeyard-database-driver`, or pass the macOS app bundle.

```bash
python3 scripts/demo-database-manager.py --app /path/to/Codeyard.app
```

The launcher opens Database Manager with a disposable SQLite file and starts each available local
PostgreSQL, Oracle MySQL, and MariaDB fixture on loopback with TLS. It needs Python 3 and Bash. The
server fixtures also need OpenSSL and matching [database tools](environment.md) on PATH. If you have
separate installations, pass `--postgres-bin`, `--mysql-bin`, and `--mariadb-bin` with their respective
`bin` directories. Unavailable engines are reported in the terminal and the remaining demo still opens.
Add `--check --require-all` to verify the package and read the same sample with all four engines
without opening a window.

Use **Open local SQLite…** for the printed file. For a server, use **Database connections…**, select
the engine, enter the printed address, select **Choose a PEM CA certificate…**, and use the printed
CA file and one-time password. Saved profiles appear first when available. Use the ad hoc connection without saving it.
With a connection open, use **Open database object…** or find a table in the catalog. Try the full name
`main.demo_orders` in SQLite or `public.demo_orders` in PostgreSQL. Open `demo_orders`,
add a **Filter…** on `status` containing `paid`, then open **New SQL tab**. Type
`SELECT id, amount_cents FROM demo_ord`, accept the table suggestion, and run the query. Return to
the data tab to check the saved filter. In SQLite, add a second filter on
`amount_cents` after the first and choose two columns in **Sort…**. Confirm both
filters apply, sort priority is shown, and the page keeps those settings when
you switch tabs. Export matching rows and compare their order with the grid.
Resize the window to repeat the exercise at a narrower width.
Drag a data column's right edge and check that its header and cells stay aligned.
Resize a SQL result column by focusing its edge and pressing Right. Check that
switching tabs and refreshing a compatible table or result preserve its widths.
Press Home on the focused edge to restore the default width.
Open a table or result with more columns than fit on screen. Toggle **Pin first
column**, scroll to the right, and check that the first header and its cells
stay aligned on the left. Check that the scrollable cells stay to the right of
the pinned column and that toggling the pin off restores ordinary scrolling.

Run the large-catalog object finder regression with
`cargo test --offline --locked -p app --bin codeyard --features gpui/runtime_shaders native_database_object_finder_opens_beyond_catalog_page`.
The default test creates an isolated SQLite database. To exercise a TLS server through the same desktop test,
place the matching `codeyard-database-driver` beside the Cargo test executable and set
`CODEYARD_TEST_OBJECT_LOOKUP_ENGINE` (`postgres`, `mysql`, `mariadb` or `sqlserver`),
`CODEYARD_TEST_OBJECT_LOOKUP_ADDRESS` (`user@host:port database`), `CODEYARD_TEST_OBJECT_LOOKUP_SCHEMA`,
`CODEYARD_TEST_OBJECT_LOOKUP_CA` (PEM file) and `CODEYARD_TEST_OBJECT_LOOKUP_PASSWORD`.
Use a disposable database with 1,000 readable tables named `a_0000` through `a_0999`,
a readable `zzz_lookup_target` table containing a single integer `42`, and a `zzz_lookup_hidden` table
in the same schema without metadata or read access for this login. The test checks exact lookup,
partial results, the 100-match limit, permission scope and stale responses.


To check SQL suggestions with a screen reader, open a new SQLite SQL tab and type
`SELECT id FROM demo_ord`. Press Control+Space followed by Down and Up. Check that
each arrow announces the active suggestion once and keeps keyboard input in the
editor. Opening or filtering the list should leave the explicit selection
announcement quiet. Press Escape to dismiss the list without changing the draft.
Open it again and press Tab to insert the active option at the caret.
Type a fragment that matches no object and press Control+Space. Check that
**No SQL suggestions here.** appears and is announced, then press Escape to dismiss it.
Repeat with VoiceOver on macOS and NVDA on Windows. Record the spoken phrases
separately from accessibility events.

For compact catalog sizing, keep a data tab open and vary the catalog search
between no matches, one match, and more than three matches. Check that the
results gain space when the list shortens, that the empty status stays next to
the search field, and that the scrollable list can reach its last item with
the keyboard. At 900 px repeat with the Explorer sidebar open and closed.

For PostgreSQL schema review, open the prefilled **Demo desired** profile, enter its demo password,
and compare its `public` schema with `public` in **Demo current**. Enter the second password when
prompted. The comparison proposes adding `reviewer_rank INTEGER NOT NULL DEFAULT 0` to
`demo_orders`. Open **Review changes…** to see the exact staging target and SQL, then back out
before confirmation. The prefilled profiles contain endpoint and CA metadata. Entered passwords
are used for that session. The demo policy limits reviewed writes to the disposable PostgreSQL
staging target. Any system-managed database policy still applies.

The launcher uses a temporary workspace, settings, and state. Quit the demo application to stop the
fixtures and remove the sample files. It uses generated sample data and local server credentials.

Build the Codeyard test executable and the native database companion. Put the companion next to the executable
printed by Cargo, then run the same workflow for each engine.

```bash
cargo test --locked -p app --bin codeyard --features gpui/runtime_shaders --no-run
scripts/build-database-driver.sh target/debug/deps
scripts/test-native-database-preview.sh sqlite path/to/codeyard-test-executable
scripts/test-native-database-preview.sh postgres path/to/codeyard-test-executable
scripts/test-native-database-preview.sh mysql path/to/codeyard-test-executable
scripts/test-native-database-preview.sh mariadb path/to/codeyard-test-executable
```

The SQLite and PostgreSQL runners also exercise **Check SQL** in the editor. They check the selected statement against the fixture schema and verify that the previous result and query history survive diagnosis.

Use the same app test executable and companion to check **Database connections → Session activity** on a disposable TLS server.
Choose the engine installed on the machine, or run all three commands to cover the supported servers.

```bash
python3 scripts/test-native-session-activity.py postgres path/to/codeyard-test-executable
python3 scripts/test-native-session-activity.py mysql path/to/codeyard-test-executable
python3 scripts/test-native-session-activity.py mariadb path/to/codeyard-test-executable
```

The runner checks the empty view and then keeps a second login session open in the fixture database. On PostgreSQL it also establishes two advisory-lock waits. It checks the blocking session ID for a same-login holder and an empty blocker field for a holder using a different login.
The 660 px GPUI test refreshes the report, simulates a connection failure, and checks that the last snapshot and SQL draft survive.
It runs a query, selects it from this connection’s local history, and checks that its estimated plan opens in a new tab with the previous query result preserved.
Use `CODEYARD_TEST_PG_BIN` or `CODEYARD_TEST_MYSQL_BIN` to select the matching server and client tools when they are outside PATH.

The runner uses a temporary SQLite file or a disposable TLS server. Choose the PostgreSQL, Oracle MySQL or MariaDB
installation using the corresponding [fixture settings](environment.md). The five simulated window sizes
(660×780, 900×600, 1280×800, 1920×1080 and 3840×2160) cover
opening a connection, finding a qualified table with the keyboard object finder, applying a filter, accepting a SQL
completion, running the query, and returning to the filtered table. At the two largest sizes the runner measures the
catalog, editor and result grid and checks that their bounds stay separate. At a narrow width, the runner verifies that
folding **Tables and views** increases the grid area. The SQLite test checks that opening the File Explorer can
trigger the compact layout inside a 900 px window. It uses Tab to move from the disclosure to the search field and
Shift+Tab followed by Enter to fold the list again. It sends both press and release events for Enter and Space to
verify that the catalog toggles once and confirming a filter keeps the picker closed. The server fixtures also add a
table through a separate database session and check that the schema refresh exposes it. A separate SQLite test renames a quoted table
outside Codeyard and verifies that switching files scopes the finder to the new catalog. The same runner tests
cancellation with a previous SQL result in view. For server fixtures it independently observes the slow query in the
database before clicking Cancel. It also switches SQLite files or saved server profiles and verifies that prior SQL
drafts return only for the matching connection and open without a result. The runner checks that **Cancel query**
is inside the SQL editor, including after switching to a second server SQL tab while the query is running.
Capture visual evidence separately from a real window using only sample data.

Script checks cover the pending state, the transition to execution after every
statement is prepared, and cancellation while a later statement is running.
A script with a rejected statement preserves the previous result and history.
Parameter discovery and validation errors leave the execution signal unset.
Driver tests also fail the whole preview if a clipped result stream reports a
read error while closing.

The SQLite completion regression verifies the SQL editor's link to the painted suggestions, selection changes,
and acceptance through an accessibility action. Arrow navigation updates one polite status with the exact active
label while the editor keeps keyboard focus. Accepting a suggestion or leaving the editor removes the status.
Reopening suggestions for a different token invalidates an action from the previous list. The PostgreSQL,
MySQL, and MariaDB preview runner checks suggestion exposure around its live column-completion flow.

The cancellation case uses a 260-row, 40-column query. It checks the 200-row and 32-column preview limits,
the eight-column overflow indicator, and the exact values at the first and last visible cells. At 660, 1280,
1920 and 3840 px, the runner checks that rendered body cells stay within the horizontal viewport and its small
adjacent buffer. It verifies both axes through keyboard navigation and compares the full previous preview
after cancelling a second query.

The same runner exercises **Run script** against all four engines. It checks
that each result is selected independently, export uses its exact SQL, a
script containing a write leaves the previous result in place, and cancelling
while a later statement is running discards all new results. The SQLite test
also checks result navigation in the accessibility tree at 660 px.

The live server workspace test submits an incorrect fixture password, then
connects with the correct one. It verifies separate accessible messages for
permission denial, syntax errors and successful zero-row results. The denied
query and the denied second statement of a script both preserve the previous
grid. The zero-row result keeps its columns and export statement. The native
companion fixture tests also check TLS trust failures and connection refusal.

For selected-row transfer, use the same paired application test executable and companion with
`scripts/test-native-mysql-transfer.sh mysql path/to/codeyard-test-executable` and
`scripts/test-native-mysql-transfer.sh mariadb path/to/codeyard-test-executable`. The runner verifies
the mixed insert, update and delete batch on Oracle MySQL and the insert and update batch on MariaDB.
On Oracle MySQL it adds a foreign key in a hidden schema after review, checks
that application rolls back the batch, and compares again to verify that target
deletion is unavailable. On MariaDB it checks the reason shown while preserving
target-only rows. Both fixtures check the target independently after applying.
The pinned MySQL and MariaDB CI matrix also runs the Go transfer test against disposable TLS servers.

Run `scripts/test-native-signed-defaults.sh postgres path/to/codeyard-test-executable` to exercise
the required-column migration preview on a disposable PostgreSQL server. Use `mysql` or `mariadb`
for the same check with the corresponding local fixture. The runner copies the reviewed SQL,
applies it to the fixture, checks existing and new rows with a separate client, and compares again.

Run `scripts/test-native-postgres-schema-apply.sh path/to/codeyard-test-executable` with the paired
native companion to exercise the PostgreSQL in-app review and apply flow. The runner provisions
disposable TLS schemas and independently checks the data after cancelling, after a change to a
reviewed table, and after policy revocation. It then verifies the confirmed changes, default
backfill and untouched manual difference before comparing the schemas again.

The live PostgreSQL companion suite also covers target lock contention and a lost commit reply.
The reply-loss test waits for PostgreSQL to acknowledge the commit, then closes the client connection
without forwarding that acknowledgement. The driver reports an unconfirmed outcome and sends no
second write. A separate TLS connection verifies the committed columns and backfill.

For the MySQL-family companion and desktop paths, use the disposable TLS runner
with the matching [vendor tools](environment.md). With no app test path it runs
the companion's live review and apply suite.

```bash
scripts/test-native-mysql-schema-apply.sh mysql
scripts/test-native-mysql-schema-apply.sh mariadb
scripts/test-native-mysql-schema-apply.sh mysql path/to/codeyard-tests \
  native_workspace_reviews_and_applies_mysql_family_schema_change --nocapture
scripts/test-native-mysql-schema-apply.sh mariadb path/to/codeyard-tests \
  native_workspace_reviews_and_applies_mysql_family_schema_change --nocapture
```

The desktop test compares two saved schemas, reads the exact reviewed SQL,
returns without changing the target, then applies and compares again. A separate
connection checks the new column, unchanged rows and remaining manual difference.
Place `--multi` before `mysql` or `mariadb` to exercise two ordered `INT` additions in one
instant `ALTER TABLE`. The desktop fixture checks both columns are absent after a stale
review and verifies both ordinals, NULL defaults and preserved rows after apply. The
companion's live cases also cover an unsupported second addition and lost acknowledgement
for the combined statement.

Use `--multi-table` before the engine name to exercise a three-table review.
The fixture changes the second target after review. It checks that the first
table commits, the second stops, and the third receives no change. Compare
again to read the latest target and review the remaining two tables. The
fixture verifies the applied and remaining columns, preserved source and
target rows, and prior progress independently of the result controls.

Run `scripts/test-native-large-data-compare.sh path/to/codeyard-tests` with the
paired companion to exercise the desktop comparison on two disposable TLS
PostgreSQL tables with over 10,000 rows each. Pass `mysql` or `mariadb` before
the binary path to run the same test with the corresponding vendor tools.
The test checks all four counts, sampled composite keys and return to the
original table. Add `--write` before the optional engine to review and apply
one insert and one update above the 10,000th key. The fixture verifies all
source and target rows independently, including the preserved target-only row.
The companion live
suite covers PostgreSQL, MySQL and MariaDB signed composite key scans, exact
scalar fingerprints, upper-key fencing, stale layouts, and indexed selected-row
transfer with conflicts and replay. The live driver test also checks exact
keys and revisions across ten 1,024-row pages and rejects a request for
1,025 rows.
Add `--unsigned-keys` before the optional mode and engine to run the MySQL
or MariaDB fixture with a mixed signed and unsigned composite key. It uses
zero and 4,294,967,295, verifies displayed and reviewed keys, and checks
insert, update, and reconciliation results through an independent connection.
Add `--uint64-keys` before the optional mode to exercise a mixed signed and
`BIGINT UNSIGNED` primary key on MySQL or MariaDB. The runner checks
`9223372036854775808` and the two highest unsigned values at tied key positions.
Write and recovery modes verify reviewed keys, complete destination and source
rows, and digest-only checkpoints.
Add `--uuid-keys` before the optional mode and `postgres` to run the PostgreSQL
fixture with a mixed `BIGINT` and `UUID` primary key. It checks tied integer
values at both UUID endpoints, reviewed keys and postimages, and durable
checkpoints that contain key digests. It supports the same recovery and resume modes.

Pass `--recover-applied` or `--recover-pending` before the optional engine
to run the desktop test twice against the same disposable state. The first
process leaves an unresolved record. The second observes either the complete
expected target rows or a pending result. The fixture checks every row
independently and verifies that the comparison itself makes zero writes.

Use `--multi-run` for a complete transfer job with 52 changes in two groups
on PostgreSQL, MySQL or MariaDB. Use `--multi-continue` to test resuming with
a saved checkpoint or `--multi-applied` and `--multi-pending` to test
reconciliation of an interrupted second group. The `--multi-source-drift`
and `--multi-schema-drift` cases change the remaining source row or target
layout between app processes and expect continuation to be unavailable.
`--multi-mixed` independently updates just one row in the interrupted group
and verifies that the other remains missing and the job stays pending.
Each fixture checks all rows and preserves an unrelated target-only row.
The continuation case also opens **Transfer jobs** from a disconnected
workspace, checks that a locked record cannot open or be removed, removes a
legacy test record, and opens the exact saved tables before explicitly
applying the remaining group.

For a desktop timing comparison, keep each app test binary beside its matching
companion. Run the default and `--multi-continue` scenarios with the same
database version and fixture. Compare the `finished in` times across repeated
runs. The default phase includes connecting, opening the table, comparing, and
returning to the data tab. In continuation mode, the second app phase includes
opening Transfer jobs, the authentication checks, revalidating the plan, and
explicit continuation. The independent lock subprocess reports its own time.

## Native database recovery support matrix

Build the Codeyard app test executable and use the DMG for the package under
review. Run the matrix on Apple Silicon with the four disposable recovery
fixtures. Use a new output directory.

```bash
python3 scripts/test-native-database-recovery-matrix.py \
  --dmg /path/to/Codeyard.dmg --app-tests /path/to/codeyard-tests \
  --output /path/to/new-recovery-report \
  --postgres-bin /path/to/postgresql/bin \
  --mysql-bin /path/to/mysql/bin --mariadb-bin /path/to/mariadb/bin
```

The runner mounts and verifies the DMG before copying its companion next to
the test executable. Use `--scratch /path/to/scratch` for disposable fixture
files and test binaries when the report and build are on different volumes.
The selected directory must already exist. Use `--postgres-tools-bin` to identify the driver-selected
client pair when its directory differs from the fixture server. If the test
vendor clients are outside the driver’s supported installation paths, use a
fixture companion via `--mysql-fixture-driver`. That override is marked in
both MySQL-family rows with its own digest. The environment guide lists the
[native recovery fixture settings](environment.md).

The output contains one log per engine and `recovery-matrix.json` after all
four cases pass. The receipt includes the platform, app version, native driver
protocol, package and executable digests, server versions and client tool
versions. It measures the verified backup’s age at confirmation and elapsed
time through the result notice and independent destination checks. Each time
describes the fixture in that row. The age describes the verified artifact.

The signed Windows release check also runs the installed companion against a
new PostgreSQL cluster bound to loopback with a disposable CA and SCRAM logins.
The test compares schema and data independently and checks occupied targets,
truncated archives, insufficient privileges, and repeat application. Use the
script with an installed companion and the PostgreSQL server tools for a local
run on Windows or macOS. When given the packaged app, it also requires mutual TLS
and verifies redacted rejection of an unrelated CA with the same subject and a
server name missing from the certificate. With `--exercise-cancellation`, the
fixture waits for a live COPY within the restore transaction and then sends cancellation.
It checks that the companion reported an unknown outcome and that the target
remains private and empty after the server rolls back.

```bash
python3 scripts/test-packaged-postgres-recovery.py \
  --driver /path/to/codeyard-database-driver --postgres-bin /path/to/postgresql/bin \
  --exercise-cancellation
```

Use the existing PostgreSQL and MySQL-family recovery runners for negative
cases. The PostgreSQL acknowledgement-loss case uses real `pg_restore` to
commit a restore before withholding its completion. A separate connection
checks the destination and retry must refuse the occupied name. The SQLite
recovery library tests cover cancellation and a file or WAL journal appearing
after staging has started. They check that the competing files are preserved.

## Managed database audit acceptance

Build the Codeyard test executable and place its paired database driver beside it.
Build the [audit collector](database-audit-delivery.md#collector-setup) separately, then run:

```bash
scripts/test-native-database-audit.py /path/to/codeyard-test-executable /path/to/codeyard-audit-receiver
```

The runner starts disposable loopback PostgreSQL and HTTPS collector processes. PostgreSQL and OpenSSL
must be available for the [PostgreSQL fixture](environment.md). The test goes through the application’s SQL
review and confirmation controls. An independent read-only connection checks the rows after an untrusted
collector CA, a successful write, an unavailable collector, a successful write after restart and live
token rotation, and a blocked write after offboarding. The runner creates a verified backup while the collector is live
and exports its independent checkpoint before the restart. It also captures a stopped collector
against the final checkpoint. The final ledger must extend the first checkpoint. The first backup
must fail against the newer checkpoint without publishing a checkpoint file.
The app's heartbeat must leave the audit sequence unchanged. The live collector reports the native test
installation before its first heartbeat, after contact and after its threshold expires.
The fixture also drops two replies over TLS after the real collector commits the matching events.
A lost `Started` reply must prevent SQL dispatch. A lost `Applied` reply must preserve the committed
write and show its successful result. In each case a fresh test process opens the audit history,
reconciles the exact saved receipt, and leaves no pending delivery. PostgreSQL statement logs
confirm three authorized SQL writes from the first installation. The ledger verifies eight events from
the native test installation for four reviewed attempts, including the attempt blocked by the
lost `Started` reply.

The second native installation uses a separate Codeyard process, config, state, and collector credential.
The collector rejects credentials presented for the other installation. The second installation confirms
a reviewed PostgreSQL write, exits, and relaunches with the same local history after the first installation
is revoked. The second confirmation advances its chain from sequence 2 to 4. PostgreSQL independently
confirms two dispatches to the second installation's fixture table. The final version 3 checkpoint
covers both histories. A copy of the final backup must verify independently against that
checkpoint and start a separate HTTPS collector. The restored collector must serve the active
peer's exact final head and reject both credentials from the revoked installation.

The fixture provides the collector trust and token
directly to the test binary. Separate macOS transport tests exercise scoped Keychain retrieval and real
ACL handling. A hosted team pilot still requires verification from the deployed user sessions with
their managed configuration, operating-system credentials and shared collector.
The macOS workspace test job runs this acceptance flow against PostgreSQL 17.

To rehearse the package gate, place the exact packaged companion beside the test executable and pass the
packaged app executable and a new report path.

```bash
scripts/test-native-database-audit.py /path/to/codeyard-test /path/to/codeyard-audit-receiver \
  --packaged-app /path/to/Codeyard.app/Contents/MacOS/codeyard --report /private/path/audit-verification.json
```

The runner checks that the two companion files have identical digests. The packaged app validates a
public enrollment document for the live test collector and rejects invalid documents. This uses stdin
and disposable app state. The live write scenarios run in the same-source test executable with the
packaged companion. Fixed machine-path deployment and the production user credential still belong to
the managed device acceptance run.

## Native database TLS and SSH acceptance

The SQL Server companion acceptance lane uses a disposable SQL Server 2022
container on Linux x86-64. Database CI and signed release runs call the same workflow.
Release tags and signed rehearsals require a successful run for the candidate commit.
The workflow saves `sqlserver-database-verification.json` after checking the SQL Server
build, encrypted cancellation, saved desktop TLS rollover, and the managed desktop edit.
The receipt includes counts of matching and rejected range and pagination cases across
the preview, CSV and JSON Lines, including pagination within nullable and temporal
ranges. The writer fixture also rejects a previously reviewed row edit after an UPDATE
trigger is added. The reader checks that the row versions and the trigger's witness table
are unchanged.
The receipt records the source revision, companion protocol, and SHA-256 digests of the
Linux companion and desktop test executable. The signed release gate checks the revision
and protocol against the candidate and requires each recorded check to have passed.
It checks verified TLS, rejected credentials and
trust settings, catalog visibility, completion metadata, and two pages of
table data. Structure checks cover column types, an identity and primary key,
defaults, a computed column, an index, a foreign key, and a view definition.
The ER diagram checks inbound, outbound, self-referencing and composite keys,
including relationships across schemas and the omission of unreadable peers.
The desktop column comparison refreshes both tables and checks a type and
nullability change, a source-only column, and a target-only column. It accepts
complete column metadata with a hidden foreign key and refuses a target with
incomplete column metadata.
The mocked desktop trust update checks a rejected CA, a verified replacement,
and a switch to the system trust store. It checks the exact saved profile and
credential identity after each attempt. The real-server fixture restarts the
same disposable SQL Server with a certificate from an independent CA, tests
both trust sources, and confirms the original table data is still present.
Two desktop test processes share a private profile store across the restart.
The second process verifies that the old CA fails, updates the saved profile
through Database Connections, and opens the same table through that profile.
The test checks that the restricted SELECT path returns exact typed values,
honors comparisons, text patterns, NULL checks and ordering, caps results, and
rejects writes and unsupported statement forms. Shared cases check that SELECT, CSV and JSON
Lines select the same rows with mixed AND/OR precedence, explicit groups, and bound NULLs.
TOP checks exercise zero results, exact bounds, the
200-row preview limit, and export of results beyond the grid limit. The desktop
test checks completion after TOP, saving and reopening a parameterized draft,
the parameter form for preview and export, and preservation of the last result
after rejection or cancellation. The hosted Linux fixture observes blocked
previews and CSV and JSON Lines exports on SQL Server before cancelling them.
The server must report `encrypt_option=TRUE` for each exact blocked connection.
Each request must disappear while the independent transaction still holds its
lock. Parameter checks cover
first-use discovery, repeated names, exact typed bindings, and rejection of
missing, extra or incompatible values. Export checks exercise full values beyond
the grid preview, query and table filters, decimal, binary and NULL encoding,
and refusal of an oversized value without a success receipt.
Pattern tests compare ordered preview, CSV, and JSON Lines rows for Unicode
patterns, SQL Server wildcards, bound values, and both matching operators.
For temporal predicate acceptance, compare the selected rows across preview, CSV,
and JSON Lines. Exercise equality, inequality, and ordered comparisons against
`DATE` and `DATETIME2` columns using both quoted literals and **Text** parameters.
Check a calendar boundary and all seven fractional digits for `DATETIME2`,
rejection of invalid dates, excess precision and offset-bearing values, and the
existing behavior of bound SQL NULL in equality and inequality conditions.
For `IN` and `NOT IN`, compare the ordered rows from preview, CSV, and JSON
Lines with literal and named values, repeated names, and both literal and
bound NULL. Include a nonmatching row with NULL in the list, a nullable
column, and an `OR` branch that keeps a row when the membership test is
unknown. Exercise lists of one and sixteen values and refusal of empty
lists, seventeen values, trailing commas, incompatible types, expressions,
and subqueries.
For global counts, compare preview, CSV, and JSON Lines for the same filtered
rows. Exercise `COUNT(*)`, NULL-skipping counts on a readable column,
`COUNT_BIG`, and output aliases. Check zero counts on an empty match and zero
result rows with `TOP 0`. Cover the 16-expression limit and rejection of
duplicate output names, `DISTINCT`, and `ORDER BY` on a global count.
For grouped counts, compare preview, CSV, and JSON Lines with one and three
keys, `COUNT(*)`, and `COUNT_BIG(column)`. Check NULL grouping, zero groups
when no rows match, and `TOP` limits on groups including zero. Verify default
ascending key order and ties when sorting by a count alias or a subset of
the keys. Use long text keys that share a preview prefix but have different
suffixes to verify distinct groups, ordering on full values, and complete
exported keys. Exercise reordered keys in `GROUP BY` and reject missing or
extra keys, four keys, XML keys, `HAVING`, `ROLLUP`, `CUBE`, and `GROUPING SETS`.
Pass the same-revision application test executable as `--app-tests` to exercise
the connection picker, table pagination, and Structure tab with this container
and companion.

The hosted Linux x64 job adds `--machine-policy-namespace` to exercise reviewed
integer, bounded `nvarchar(n)`, and exact decimal and numeric cell updates
under an administrator-owned machine policy. The fixture installs this policy
in a private mount namespace and launches the companion
as an unprivileged user. An independent SQL Server connection checks the applied
value, stale row versions and replay rejection. The text fixture verifies raw
UTF-16 bytes for Unicode, trailing spaces, empty text and NULL, and rejects
values over the UTF-16 storage limit or NULL for a required column. The decimal
fixture compares exact fixed-scale SQL readbacks for 38-digit precision,
negative and fractional values, trailing zeros, and NULL. It also checks that
wrong precision, scale, encoding, and stale approvals leave both the values
and rowversion unchanged.

The same fixture reviews mixed integer, text, and decimal changes on a single
row and confirms a single update for batches of two, three, and eight cells.
Independent SQL readback checks the exact values and one rowversion advance per
batch. It also verifies that a stale review, changed values or order, replay,
duplicate or excess columns, or a column without UPDATE permission leaves the
whole row unchanged.

With both options, the job also starts a fresh desktop session for each
single-cell type and the mixed batch, using the same companion under the
protected policy. Each test opens its own table, stages the values, cancels
the first confirmation, then reviews and applies the changes. The test checks
the refreshed row and local audit receipt. Independent SQL readback checks the exact values,
unchanged neighboring row, and one rowversion advance in each session.

The signed Windows package gate separately exercises the installed companion's
Win32 cancellation event for CSV and JSON Lines SQL Server exports. A private
loopback listener waits for the companion's TDS PRELOGIN packet and keeps the
negotiation pending. The test signals the event after observing the packet
and requires the companion to exit with status 1, emitting only the native
banner and cancellation acknowledgement. Both formats exercise table exports
and exports of a bound SELECT. The Windows `sqlserver_export_cancellation`
receipt records both pass results and the hashes of the installed companion
and the same-source test executable.

The signed macOS DMG and portable archive each exercise connection cancellation
in the packaged desktop. A disposable loopback listener records the SQL Server
companion's encrypted TDS PRELOGIN request and sends no response. The desktop
must report cancellation, close the socket before sending login data, and start
a fresh connection when the user retries. The package receipt binds these
checks to the application and companion hashes and the native protocol.

```bash
scripts/build-database-driver.sh /tmp/codeyard-sqlserver-companion
python3 -I -B scripts/test-native-sqlserver.py --driver /tmp/codeyard-sqlserver-companion/codeyard-database-driver
```

The live driver matrix checks PostgreSQL, Oracle MySQL, and MariaDB with a trusted TLS root, a
missing root, a different root with the same common name, and a mismatched host name. It verifies
that the original trust configuration still connects. PostgreSQL also distinguishes a wrong password
from a server rule that rejects a correct password because a client certificate is required.
Each matrix row also verifies reviewed SQL writes with bound Unicode text and an integer against
PostgreSQL and the selected MySQL-family engine. The runner requires the expected target and
independent reader checks to execute and pass.

The PostgreSQL and MySQL-family desktop regression retains the scheduled job
and checks that it resolves through the same profile after verified CA rotation.
Use the disposable recovery fixtures to test that same job against a real CA
change and restore the resulting backup into a new database. Supply the
same-revision application test executable with its sibling database driver.

```bash
python3 -I -B scripts/test-native-database-scheduled-tls.py postgres path/to/codeyard-test
python3 -I -B scripts/test-native-database-scheduled-tls.py mysql path/to/codeyard-test
python3 -I -B scripts/test-native-database-scheduled-tls.py mariadb path/to/codeyard-test
```

The test runs the scheduler before and after the server changes its CA.
It verifies a failed attempt with the old trust, updates the saved profile in
the Connections picker, and checks the successful backup and original history
under the same job ID. Independent queries check the restored data.
The desktop and background workers also check that a held profile transaction
leaves the due time and recovery history untouched. A companion fixture verifies
the profile can be updated again after the request is sent and during archive
streaming.
The Windows standard-user release probe also holds the profile lock across a
separate packaged backup process. It requires unchanged recovery state and an
empty backup directory, then runs and independently restores the backup after
releasing the lock.

The saved-login regression opens a password prompt, replaces the saved CA,
and submits the old prompt. It checks that the prompt closes and no companion
request starts. An unchanged profile is tested through the same picker.

Run the OpenSSH tunnel case with PostgreSQL tools, OpenSSH, and Python on a disposable test host.
Set `CODEYARD_TEST_PG_BIN` to the PostgreSQL bin directory as needed.

```bash
scripts/test-native-database-ssh.py bash -ec '
  cd extensions/database/driver
  go test -mod=readonly -tags sqlite_dbstat -race -run "^TestLiveSSHBastion" -count=1 -v .
'
```

The runner starts a private loopback PostgreSQL cluster and OpenSSH server. The tests reject
unknown and changed SSH host keys, retain TLS host verification through SSH, and cut the connection
after PostgreSQL starts executing a read. The interrupted read must return a connection failure
without a result grid. A new read must reconnect through the same strict SSH alias.
The same fixture can run the app test
`native_workspace_connects_to_tls_databases_via_trusted_ssh_bastion` with the
paired companion beside the test executable. It checks that the connection
header exposes the SSH alias and the TLS trust source at 660 px and after
reconnecting a saved profile. A saved profile with a mismatched server name
shows a TLS error without reopening the password prompt.

Test the headless client-certificate check with the paired application and driver:

```bash
scripts/test-native-database-client-connection.py /path/to/codeyard
scripts/test-native-database-client-connection.py --engine mysql /path/to/codeyard
scripts/test-native-database-client-connection.py --engine mariadb /path/to/codeyard
```

The PostgreSQL case also accepts a mounted macOS app bundle. Each fixture
requires the disposable client certificate for its test account. It checks
a successful connection, a replacement CA with the same name, the wrong
server name, a mismatched key, an incorrect password, and a missing key.
The process must return only the expected versioned status. A final
connection confirms that the valid identity still works.

Use the same disposable fixture with the application test binary to exercise
the desktop certificate picker and read a real table without enabling writes:

```bash
scripts/test-native-database-client-connection.py --command /path/to/codeyard-test \
  native_workspace_reads_with_a_tls_client_certificate --nocapture --test-threads=1
```

On macOS, the ignored `client_identity_vault_round_trips_in_scoped_macos_keychain`
test uses a private temporary Keychain. It confirms that the production
credential reader accepts the complete identity and rejects incomplete,
modified, or different-account credential entries. It also verifies that cleanup
is repeatable and preserves credentials belonging to a different account.
Run the profile interruption regression with the same test binary.

```bash
/path/to/codeyard-test saved_profile_credential_recovery_survives_process_interruption --test-threads=1
```

The test terminates a writer process at fixed points during save and removal.
A second process verifies that the writer holds the catalog lock before
termination. A fresh process then cleans the interrupted operation and preserves
committed profiles and unrelated entries in a temporary file-backed vault. The
signed Windows package gate runs this test and a separate Credential Manager test.

The desktop fixture also opens a saved profile whose vault entry is absent
and verifies that it stays disconnected without a password-only retry.
The driver suite forces a second physical connection without a client
certificate request and checks that it fails before executing SQL. It runs
this case for PostgreSQL and MySQL with TLS 1.2 and TLS 1.3. Native protocol
23 ensures that the app and companion both implement this requirement.

