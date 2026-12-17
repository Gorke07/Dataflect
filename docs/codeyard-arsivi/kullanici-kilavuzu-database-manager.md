## Database Manager

Database Manager is an unfinished alpha preview. Workflows and engine support may change.

Open **Database Manager** from the left activity bar or the command palette, then
choose **Open local SQLite…**. Search the catalog to open a table or view in a
data tab. **Open database object…** (Cmd+Shift+O on macOS, Ctrl+Shift+O on
Windows and Linux) searches the active connection by object name, schema, or
kind. When the tree contains more than 1,000 tables and views, the picker
initially filters the first 1,000. Type part of a name and choose **Search entire
catalog** for up to 100 visible matches. A longer search narrows the results.
Enter an exact `schema.object` to open it directly, for example `main.orders`
in SQLite. Double-quote each identifier containing a dot or a space.
Choosing an already open object returns to its tab. Use the **Tables and views**
button to show or hide the catalog. Hover over a truncated table name to see its full name.
The workspace header shows the active connection and its current environment.
The left pane lists saved connections above the schema tree. Expand a schema
to browse its tables and views. In SQLite, click **main** to collapse or
expand the list. Searching the catalog expands it automatically.
Tables and SQL editors share the top tab strip. Middle-click a closable tab
to close it. The footer shows the preview row count, visible column count
and, for queries, elapsed time.
Use **Search rows…** to find literal text across the table’s searchable columns.
Search runs before pagination, combines with column filters, and applies to
table exports. Clear the search field and apply it to restore the full view.
Use **Columns…** to choose the columns shown in the current data tab.
Use **Inspect row** below a table or query result to see the selected record
as a form or as JSON. In a SQL result, click a row number or focus the grid and
press Shift+Space to inspect the current row. Select another row to update the
inspector while keeping the form or JSON view. In a table, row numbers and
Shift+Space still select rows for bulk actions. The inspector opens
on the right in a wide workspace and below the grid in a narrow one.
Choose **Copy JSON** to copy the record. JSON identifies values that are
only available as previews. In a table, choose **Follow foreign key…** to
open a related record in a read-only SQL tab when the required key values are
available in the loaded row.
Right-click a table's data grid or choose **Data actions…** to see the available operations.
On SQLite, PostgreSQL, MySQL and MariaDB, **Open as SQL…** builds a read-only
query from the chosen columns and the table’s current search, filters and sort order.
The SQL and preview open in a new tab. **Design table…** drafts `CREATE TABLE`
SQL for the connected database. Enter the table and column names, then choose
column types and key constraints to update the DDL preview.
**Schema ER diagram** lists tables in the active schema on SQLite, PostgreSQL,
MySQL and MariaDB. Search for a table and select a relationship to inspect the
other table’s columns and foreign keys. **Open table data** opens that table’s rows.
On PostgreSQL, MySQL and MariaDB, **Compare table schema…** compares the selected
table with its namesake in a schema on another saved connection for the same engine.
Choose the target connection and schema, then **Preview migration SQL** to inspect
supported changes for that table.
**Analyze results…** groups loaded rows by a column and charts each group’s
count. It starts with the column that has the fewest distinct values among
columns with repeated values, 2 to 24 groups and no clipped cells. If none
qualify, it starts with the first column. Choose another column under **Group by**
to change the chart. You can also compare loaded table, view and SQL results
with the same columns in the same order. **Compare results…** lists the other
results in the current SQL editor first, followed by the active previews in
other documents. Comparing two runs leaves the draft and selected result intact.
The comparison shows up to 24 distinct rows whose counts differ, with one
count column per result. The summary includes all loaded rows with complete
values and reports how many rows were skipped because of clipped values.
Columns outside the loaded previews are excluded.
**SQL notebook** keeps Markdown notes and read-only SQL cells together. Run
one statement per SQL cell against the active connection. **Save notebook as…**
saves the cell text in a Codeyard `.sqlbook` file. Reopening a notebook restores
its cells, and each query can be run again when connected.
In data tabs, a pencil marks a staged update and a minus marks a pending row
deletion. **Review changes** shows the batch before you apply it. In a SQLite
data tab, you can visit **Structure** and another SQL tab, then return to review
the same pending edits.
Tab and Shift+Tab move between controls. Enter or Space activates the focused
toolbar button. Use **New SQL tab** to keep independent drafts and results. Use
**Run statement** or Cmd+Enter on macOS and Ctrl+Enter on Windows and Linux to
run the read-only statement at the cursor. With an explicit selection, the
button changes to **Run selection** and the same shortcut runs that selection.
Select a single statement if Codeyard cannot determine its boundaries.
On SQLite and PostgreSQL, **Check SQL** prepares the selected statement or the
statement at the cursor without running it. The editor keeps your draft, result
grid and query history. Use Tab to reach **Check SQL** and Enter or Space to
activate it. If the engine identifies an error position, **Go to issue** moves
the caret to its line and column. **Dismiss** returns focus to the editor.
SQLite checks a single read-only statement that returns columns. PostgreSQL
checks a single read-only SELECT or WITH statement. For named parameters such
as `{{customer}}`, the check does not request values. If PostgreSQL cannot
infer a parameter's type, add a cast such as `{{customer}}::integer`.
**Explain query** opens an expandable operator outline when the database
returns a supported plan. Use Up and Down to select a step, and Left and Right
to collapse or expand its branch. The selected step shows the estimates the
database supplied. Choose **Raw plan** to see the original response, then
**Visual plan** to return to the outline.
Each SQL editor keeps up to eight successful query previews in memory.
After a second run, choose a **Result** tab below the editor to revisit a
preview without running the query or replacing your draft. Hover over a tab
to see the start of its SQL. With the tabs focused, use Left and Right to
move between results or Home and End to reach the first or last one.
Use the close button or Delete to remove the current result while several
are open. Middle-click any result tab to close it without selecting it first.
The remaining tabs keep their original numbers. A ninth result drops the oldest preview.

Choose **Run script** to execute up to eight read-only statements from the
entire draft on SQLite, PostgreSQL, MySQL or MariaDB. Codeyard validates every
statement before execution. A successful script replaces the result tabs
with one tab per statement. Running a single statement starts a new group
after a script. Export uses the statement for the displayed result.
An invalid statement, execution error or cancellation preserves the previous
successful result and leaves the draft in place.
A successful query with zero rows keeps the column headers and export action
and shows **The query returned no rows.** Server permissions and SQL syntax
errors have their own messages. A script can identify which statement the
server rejected.
Use **Cancel query** beside the run button while a read is running. You can return to an already loaded
tab during the read. Codeyard keeps the draft and previous result after
cancellation. For eligible MySQL and MariaDB reads, the driver also applies a
server-side time limit and preserves any tighter session limit. MySQL optimizer
hints can override the session time limit.
Drag the divider to resize the SQL editor and results, or focus it and use the
arrow keys. Each server SQL tab keeps its preferred editor height.
In a table or SQL result, drag a column header's right edge to resize the column.
With the edge focused, use Left or Right, hold Shift for larger steps, or press
Home to restore the default width. Double-clicking the edge also restores the
default width. Widths belong to the open tab and its displayed columns.
Use **Pin first column** above the grid to keep identifying values visible while
scrolling sideways. The pin follows the open table or SQL result. If the first
column leaves too little room for other columns, Codeyard keeps the preference
and applies it when the grid has room again.
Numbers are right-aligned so their digits line up, and NULL is shown as a dim
italic *NULL* so it cannot be mistaken for the text "NULL". After a query, the
row count below the grid also shows how long the query took, for example
**3 rows · 12 ms**.

### Database Manager keyboard shortcuts

These shortcuts work while the Database Manager has the keyboard. A shortcut
that has nothing to act on (no data tab, nothing running) is passed on, so
Cmd+Shift+F still opens *Find in Files* outside a data tab, and Escape still
clears a row selection when no query runs.

| | macOS | Linux / Windows |
| --- | --- | --- |
| Run the statement at the cursor, or the selection | ⌘Enter | Ctrl+Enter |
| Cancel the running query or server task | Esc or ⌘. | Esc or Ctrl+. |
| Refresh the data tab (keeps search, filters and sort) | ⌘R | Ctrl+R |
| Refresh the schema | ⌘⇧R | Ctrl+Shift+R |
| Search rows in the data tab | ⌘F | Ctrl+F |
| Add a filter to the data tab | ⌘⇧F | Ctrl+Shift+F |
| Copy the selected rows as TSV (the cell without a row selection) | ⌘C | Ctrl+C |
| Open a database object | ⌘⇧O | Ctrl+Shift+O |

Escape cancels a running query even from the SQL editor, unless a picker or the
suggestion list is open; Escape then closes that first. On Linux and Windows,
Ctrl+R in a data tab refreshes it instead of opening *Switch Project*. The
palette also has **Database: Clear Filters** and **Database: Copy Selected Rows
As…**, which copies the selected rows (or the row of the selected cell) as TSV,
TSV with headers, CSV, JSON, a Markdown table or SQL `INSERT` statements. JSON
and SQL need complete values: if a selected value is only partly loaded, nothing
is copied and the status says to use CSV or TSV, where a clipped value ends with
"…". In TSV and CSV, text that starts with `=`, `+`, `-` or `@` gets a leading
`'` so a spreadsheet does not run it as a formula. Each search and filter chip above the grid has a **×** that removes it, and
**Clear all filters** appears when more than one filter is set.

The SQL editor suggests tables and columns from the active file or connection. Suggestions
appear as you type. Press Ctrl+Space to show them on demand, use Up or Down to change the
selection, and press Tab or Enter to insert it. Assistive technology can read the **SQL suggestions**
list and activate a specific option. For a predicate such as `WHERE price = NULL`,
place the caret on the operator or `NULL` and press Ctrl+Space to choose **Use IS
NULL to test for a missing value**. Undo restores the original predicate.
Escape or leaving the editor dismisses the list. Choose
**Refresh schema** after modifying the database from another client to update the
catalog and SQL suggestions while keeping the current SQL drafts. Use
**Settings → Modules → Database Manager** to enable or disable the module.

Choose **Database connections…** and select PostgreSQL, MySQL / MariaDB, or
SQL Server.
Server connections use the companion database driver and require macOS 13 or
later on Apple Silicon. Local SQLite opens directly in Codeyard. Enter
`user@host:port database`, choose the TLS trust source, then enter the password
in the masked field. Pasting a URL such as `postgres://user:secret@host:5432/db`
(also `mysql://`, `mariadb://`, `sqlserver://`) into **Host** fills the engine,
host, port, database and user, and moves the password to the masked password;
query parameters such as `sslmode` are ignored, so set TLS in **Security**.
Use brackets around IPv6 addresses. The default port is
5432 for PostgreSQL, 3306 for MySQL and MariaDB, and 1433 for SQL Server. Codeyard verifies the server
certificate and hostname against the system trust store or a public PEM CA
bundle of up to 32 KiB. The default query action uses a read-only connection.
The connected workspace shows the direct or SSH route and whether TLS used
the system trust store or a custom CA. Hover over the connection name to
read the full route if the window is narrow.
In PostgreSQL, MySQL or MariaDB, open **Database connections… → Session activity…**
to see other sessions for your login in the current database. PostgreSQL also shows
**Blocking sessions** beside a lock wait. These IDs belong to visible clients
with the same login and database. A wait can have an empty blocker field when its
holder falls outside that scope. **Refresh** requests a new snapshot. **Plan a
query from my history…** opens the selected local query’s estimated plan in a new SQL tab.

Connection feedback distinguishes rejected credentials, denied database access,
TLS verification problems and an unreachable server when the driver can
identify the cause. If a saved connection's credentials are rejected, Codeyard
opens the password prompt again. A password entered there stays in memory for
that session. For a saved PostgreSQL, MySQL, or MariaDB connection that uses
password authentication alone, reconnect after changing the password on the
server. Open **Database connections… → Update saved password…** to verify and
save it in the system credential store. Choose **Keep for this
session** to leave the stored password unchanged. Saving the replacement
keeps the same profile and uses the updated credential for the next scheduled
backup.

For a saved direct connection that uses a password, disconnect and choose
**Database connections… → Update saved TLS trust…**. Select the profile and
choose a PEM CA certificate. SQL Server and PostgreSQL on macOS and Linux can
also switch to the system trust store. Codeyard verifies the new trust source
with the password in the system credential store before saving. The profile
keeps its saved SQL, environment, and scheduled recovery jobs. Future scheduled
backups use the verified trust source on the same endpoint.
If a scheduled backup becomes due during a saved password or TLS update, it
stays due and retries with the current saved credentials.
If the profile changes while its password prompt is open, choose the saved
connection again to use the current connection settings.

The SQL Server preview supports direct TLS with a SQL login. Choose the system
trust store or the server's PEM CA certificate. If a new connection fails TLS
verification, the security picker reopens with the same connection details. If
SQL Server rejects the login, the password field reopens blank and keeps the
selected trust source. You can save the connection,
search tables and views, and read data with filters, sorts, and paging.
Open **Structure** to see column types,
nullability, primary keys, defaults, and computed columns. SQL Server
permissions determine which indexes, foreign keys, and view definitions are visible.

On a SQL Server table, open **Structure → ER diagram** to see direct foreign
keys that point to or from the table, including each column pair of a composite
key. The diagram follows catalog visibility and both tables' column permissions.
Codeyard marks the diagram when it cannot verify full relationship visibility.

Open **Structure → Compare columns…** to compare two tables in the same SQL
Server connection. The comparison checks column order, types, nullability,
primary key positions, identity and generated flags, and expressions. Codeyard
refreshes the column metadata for both tables and requires a complete column
list from each.

On SQL Server 2022 and later, a saved Development or Staging profile can edit
signed integer, bounded `nvarchar(n)`, `decimal(p,s)`, and `numeric(p,s)` cells
if a protected device policy classifies the endpoint and allows writes.
On an eligible table, choose **Edit data**, **Edit cell…**, and **Stage value**.
You can stage up to eight cells in the same row, then choose **Review changes**.
Check every before and after value, then choose **Apply changes** to write the reviewed edits.
The database applies all approved cells in one update.
The table needs one signed integer primary key and a `rowversion` column.
Text edits preserve Unicode and trailing spaces. An empty text value saves an
empty string. Each text value must
fit both the column's UTF-16 code unit limit and a 4,096-byte UTF-8 limit.
Decimals support up to 38 digits of precision. Enter ASCII digits, an optional
minus sign, and exactly the column's number of fractional digits. For example,
a scale of 2 requires `10.00`. Codeyard rejects values that would need rounding.
Choose NULL for a nullable text or decimal column.
The driver checks the original values and row version again before writing.
If the review is stale, discard the staged edit and reload
the table. When the outcome is unknown, reload and compare the row before clearing
the review. SQL tabs continue to run read-only queries.

In a SQL Server **SQL** tab, run one SELECT from a schema-qualified base table.
Completion inserts bracketed table and column names. Use a column list or
`*`, optional `WHERE` filters, and optional `ORDER BY`. Combine filters with
`AND` or `OR`. `AND` takes precedence over `OR`. Use parentheses to evaluate a
group together, for example `WHERE ([status] = N'open' OR [status] IS NULL) AND [id] > 10`.
Use up to five conditions and eight levels of nested parentheses.
Choose **Cancel query** while a query is running. The last completed result
stays visible and you can run another query when cancellation finishes.
Use **Explain query** or **Explain selection** to see SQL Server's estimated
plan for a supported SELECT. Codeyard asks for any named parameters before
requesting the plan. Child operators are indented beneath their parent. Each row
can be selected to see its estimated row count and subtree cost. The database account needs SELECT permission and
the database-level SHOWPLAN permission. The estimate does not execute the
SELECT or produce data rows. [SQL Server estimated plans](https://learn.microsoft.com/en-us/sql/t-sql/statements/set-showplan-xml-transact-sql)

Use `AS` to give the table an alias. The alias can qualify columns in the
column list, filters, and sort order. It also works with `alias.*`.
Filters support equality, `<>` or `!=`, and `IS NULL` or `IS NOT NULL`.
Ordered comparisons (`<`, `<=`, `>`, `>=`) support integer values on
`SMALLINT`, `INT`, and `BIGINT` columns, exact values on `DECIMAL` and `NUMERIC`
columns, and temporal values on `DATE` and `DATETIME2` columns.
For temporal equality, inequality, and ordered comparisons,
use `YYYY-MM-DD` for `DATE` and `YYYY-MM-DDTHH:MM:SS` for `DATETIME2`. You can append
a decimal point and one to seven fractional digits to a `DATETIME2` value.
Supply these values as single-quoted literals or **Text** parameters without
time-zone offsets. Preview, CSV, and JSON Lines use the same comparison rules.

Use `BETWEEN` for an inclusive range and `NOT BETWEEN` for values outside
the range on these integer, decimal, and temporal columns. Each bound may be a literal,
a matching named parameter, or SQL `NULL`. SQL Server evaluates NULL bounds
with three-valued logic. Preview and both export formats keep those semantics.
For example, `WHERE [ordered_on] BETWEEN {{start_date}} AND {{end_date}}`
accepts two **Text** parameters for a `DATE` column. [SQL Server range semantics](https://learn.microsoft.com/en-us/sql/t-sql/language-elements/between-transact-sql)

For `DECIMAL` and `NUMERIC`, write a fixed-point literal such as `12.34`
or enter the same digits as a **Text** parameter. These values work in equality,
ordered comparisons, ranges, and membership lists. Use a period for the fractional
separator. Codeyard rejects values with more whole or fractional digits than the
column allows. A value with fewer fractional digits keeps its exact value.
[SQL Server precision and scale](https://learn.microsoft.com/en-us/sql/t-sql/data-types/decimal-and-numeric-transact-sql)

For a `UNIQUEIDENTIFIER` column, use equality, inequality, `IN`, or `NOT IN`
with a quoted literal or a **Text** parameter. Enter the complete hyphenated
GUID, for example `6F9619FF-8B86-D011-B42D-00C04FC964FF`. Codeyard accepts either
letter case and rejects extra characters before SQL Server can truncate the
value. [SQL Server UNIQUEIDENTIFIER](https://learn.microsoft.com/en-us/sql/t-sql/data-types/uniqueidentifier-transact-sql)

Use `IN` or `NOT IN` with a parenthesized list of 1 to 16 values. List entries
can be quoted text, signed integer or fixed-point literals, named parameters, or `NULL`.
Use values that support equality on the selected column. For example,
`WHERE [status] IN (N'open', {{state}})` and `WHERE [id] NOT IN (3, 4)`.
List entries are scalar values, so subqueries and expressions are outside
the supported scope.

With a NULL column, both predicates evaluate to unknown. With a NULL in the
list, a matching value makes `IN` true and `NOT IN` false. With no match, both
evaluate to unknown. A bound SQL NULL behaves like a literal `NULL`.
The `WHERE` clause keeps a row only when its whole condition is true, so
`WHERE [id] NOT IN (3, NULL)` returns no rows. Preview, CSV, and JSON Lines use
the same rules.

Use `LIKE` or `NOT LIKE` on
`CHAR`, `VARCHAR`, `NCHAR`, and `NVARCHAR` columns. Patterns support
`%`, `_`, and SQL Server bracket syntax. For example,
`WHERE [label] LIKE N'100[%][_]%'` treats the first percent sign and the
underscore as literal characters. SQL Server uses the column's collation
when matching patterns. Codeyard accepts a pattern of up to 4,096 UTF-8 bytes
and 4,000 UTF-16 code units. [SQL Server LIKE syntax](https://learn.microsoft.com/en-us/sql/t-sql/language-elements/like-transact-sql)

Add `TOP (n)` or `TOP n` after
`SELECT` to return up to `n` rows. Use a whole number from 0 to 100,000.
The result grid shows up to 200 rows. Query exports honor `TOP` up to the
export limits below. Use `ORDER BY` on a unique column when the same rows
must be selected each time.
For example, `SELECT TOP (10) e.[id], e.[label] FROM [dbo].[events] AS e WHERE e.[label] IS NOT NULL ORDER BY e.[id];`.

Add `OFFSET` after `ORDER BY` to skip rows in a table query or groups in a
grouped count. An optional `FETCH NEXT` limits the page size. Preview, CSV,
and JSON Lines apply the same offset and requested size within their row limits.
Use a whole number from 0 to 100,000 for `OFFSET` and from 1 to 100,000 for
`FETCH`. Both accept Codeyard **Integer**
parameters. For repeatable pages across runs and exports, keep the data
unchanged and sort by a unique key. Use `TOP` and `OFFSET` in separate
queries. [SQL Server ordering and pagination](https://learn.microsoft.com/en-us/sql/t-sql/queries/select-order-by-clause-transact-sql)

Start typing a pagination keyword after a complete sort, or press **Ctrl+Space**
to see the next keyword. **Tab** accepts the highlighted suggestion.

```sql
SELECT [id], [label] FROM [dbo].[events]
ORDER BY [id] OFFSET {{skip}} ROWS FETCH NEXT {{page_size}} ROWS ONLY;
```

To count rows across the whole filtered table, select up to 16 `COUNT` or
`COUNT_BIG` expressions. Keep the select list aggregate-only. `COUNT(*)`
counts every row selected by `WHERE`, and `COUNT(column)` counts rows where
that column has a value. `COUNT_BIG` follows the same rules and returns a
SQL Server `bigint`, while `COUNT` returns an `int`.
For example, `SELECT COUNT(*) AS total, COUNT_BIG(e.[label]) AS labeled FROM [dbo].[events] AS e WHERE e.[id] > 10;`.
`COUNT(DISTINCT column)` and `COUNT_BIG(DISTINCT column)` count different
non-NULL values using SQL Server's comparison rules, including collation for
text. Use one readable, comparable column per expression. XML, `sql_variant`,
and the legacy `text`, `ntext`, and `image` types are excluded.
Use `AS` to name output columns. The default names are `count` and
`count_big`, and every output name must be distinct.

The global count result has one row, with zero counts when no rows match.
`TOP 0` returns no rows. Global counts omit `GROUP BY` and `ORDER BY`.
Statement-level `SELECT DISTINCT` is unsupported. Preview, CSV, and JSON Lines
use the same counts and output column names.

To count by group, put one to three distinct key columns before the count
expressions and list the same keys in `GROUP BY`. Use the original column
names for the keys. Distinct count expressions also work within each group.
For example,
`SELECT TOP (5) e.[status], COUNT_BIG(*) AS total FROM [dbo].[events] AS e WHERE e.[id] > 10 GROUP BY e.[status] ORDER BY total DESC;`.
Sort by an unqualified output key name or count alias. Codeyard sorts by any
remaining keys in ascending select-list order to break ties. Without
`ORDER BY`, it sorts by all keys in that order. `TOP` limits the number of
groups returned. Rows that share the same key values, including NULLs,
form one group. If no rows match, there are no groups.

Preview, CSV, and JSON Lines use the same grouping, counts, and ordering.
The preview may shorten long key values. Exports retain full values within
the export limits. Codeyard’s grouped count syntax excludes `HAVING`,
`ROLLUP`, `CUBE`, and `GROUPING SETS`.

Use `{{name}}` for a value on the right side of a WHERE comparison or
pattern match, or for an entry in an `IN` or `NOT IN` list.
For example, `WHERE [id] >= {{minimum}} AND [label] LIKE {{pattern}}`.
**Run statement** opens the parameter form. Select a type that matches the
column and comparison. Use **Integer** for integer ranges, **Boolean** for
`BIT` equality, **Real number** for `REAL` or `FLOAT` equality, and **Text**
for patterns and temporal values. A bound SQL NULL matches no rows in equality, inequality,
`LIKE`, or `NOT LIKE` conditions. Use `IS NULL` to find missing values.
Use up to 24 distinct parameter names per statement. Repeated names use the
same value, and query exports ask for fresh values before opening the
destination picker.

Export an ordinary local SQL Server table from **Data actions…**, or export
the last successful supported SELECT from its result grid. CSV and JSON Lines
use the current table filter and sort settings, or rerun the successful statement
behind the query result. Exports include all matching rows up to 100,000 rows
and 128 MiB. A value over 512 KiB or a raw row over 2 MiB stops the export
before a file is published. CSV encodes binary values as `\B` followed by
hexadecimal bytes. JSON Lines uses a `$binary` base64 value.
Choose **Cancel export** to stop a running export. Codeyard publishes a new
file only after the stream completes and protects filenames that already exist.

For a direct connection that requires a TLS client certificate, choose **Use a
TLS client certificate…**. Select the server trust source, then the client
certificate and its unencrypted PEM private key. Enter the database password
when the server also requires one. The connection opens in read-only mode.
**Save connection** stores the password, certificate and private key in the
system credential store. The saved profile uses the same identity when reopened.
On macOS and Windows, opening Database Manager or **Database connections…**
retries credential cleanup after an interrupted save or removal. Saved profiles
keep their credentials. If the credential store is temporarily unavailable, open
**Database connections…** again after restoring access.

Administrators can validate a direct TLS connection with a client certificate
before enrolling a profile. Run `codeyard --check-database-client-connection --validate-stdin`
and supply one UTF-8 JSON document on standard input. Use `version` set to 1,
`engine` set to `postgres` or `mysql` (including MariaDB), and `address` in
`user@host:port database` form. Supply `password`, which may be empty, plus
`client_certificate_pem` and `client_private_key_pem`. Supply
`ca_certificate_pem` for a custom server CA, or omit it for system trust.
Pipe the document from your credential provider so the key and password stay
out of command-line arguments. The command checks the server identity, client
certificate presentation, and a read-only database transaction without
creating a saved connection. It returns a versioned JSON status and exits
with 0 on `verified`, 1 on failure, or 2 for invalid command arguments.

For a database behind a bastion, choose **SSH bastion…** in **Database
connection security**. Pick a host from your OpenSSH configuration or
enter its alias. Then choose the database TLS trust source and enter the
database password. Use the database hostname reachable from the bastion.
Codeyard verifies the database certificate against that hostname.

The bastion uses the system OpenSSH client with a known host key and
public-key authentication through the configured identity or SSH agent.
A missing or changed host key stops the connection. This route uses one
SSH bastion. Saved connections keep the alias with the database profile
and use the system credential store for the database password.

Expand schemas in the catalog to browse their tables and views. Search by table,
view or schema name across both open and collapsed groups. Exact object names
appear above partial matches, and Enter opens the first match. Each table and view opens a
data tab. Returning to that tab restores its page, filters, sort order and
structure. Choose **New SQL tab** for an independent draft and result. You can
keep up to 16 data tabs and 8 SQL tabs per connection. At 8 SQL tabs the **New SQL tab**
button is dimmed and its tooltip says to close one first.

Drag the sidebar's right edge to change its width. Drag the divider below
the connections list to make more room for connections or tables. Double-click
either divider to reset it. You can also focus a divider with Tab and use the
arrow keys, Home or End. In a narrow workspace the catalog takes the place
of the document until you choose a table or close the catalog. Use the arrow
keys in the list to reach more objects.

When you switch SQLite files or leave a saved server connection, Codeyard keeps
nonblank SQL drafts in memory for that file or saved profile and endpoint.
Reopening it restores the draft tabs and the selected SQL tab. Codeyard opens fresh
editors on return and runs SQL only when you choose to run it. The workspace keeps
up to eight parked SQLite files and eight parked server profiles, with an 8 MiB
text budget for each group. New drafts can displace older parked drafts at those
limits. Use **Saved queries…** to keep SQL across Codeyard sessions.

Data pages show up to 100 rows in SQLite and 50 rows on server connections,
with up to 32 columns. In both, **Filter…** supports up to five literal case-insensitive contains
conditions. Rows must match all of them. **Sort…** supports up to five columns
in priority order. Open either menu again to add, edit, or remove a condition.
SQLite uses its built-in case folding, which ignores case for ASCII letters.
Select a column header to make it the primary sort. With the column already
primary, select its header to reverse an ascending sort or remove a descending
sort. Filtering and sorting return to the first page. **Refresh data** reloads
the current settings.
The catalog shows up to 1,000 relations.
Open **Structure** for column types, defaults, constraints and index expressions.
Use **Copy definition** to copy the complete SQL body of a view when available.
**Compare structure…** shows inspected metadata differences from the selected
relation to another relation of the same kind on the connection, with source
and target shown side by side. Refresh a structure after external changes.
The comparison requires complete metadata from both relations within the
inspection limits. MySQL and MariaDB view definitions require `SHOW VIEW`.
From **Structure**, open **ER diagram** to see the selected table's incoming
and outgoing foreign keys. Arrows point to the referenced table. Composite
keys show their column pairs in order. The diagram uses the relationships
visible to the current connection and flags partial metadata when detected.
Choose **Back to structure** to return to the table definition.

Choose **Compare schemas…** in the catalog to compare the active connection
with a saved connection for the same database engine. When a comparable table
is active, **Compare…** offers both schema and table data comparisons. Select the source and
target schemas explicitly. The report shows the profile and environment on
each side, matches objects by exact name, and compares visible columns, keys,
indexes and available definitions. A restricted account can make an object or
detail unverified. Codeyard labels those gaps separately from confirmed
differences. The report reads both selected schemas without switching the
active connection. Choose **Close schema comparison** to return to the current tab.
Each snapshot is limited to 1,000 visible objects. MySQL and MariaDB can
reflect concurrent DDL during collection. Explicit database qualifiers in
view definitions can appear as definition differences across mapped schemas.

In the report, choose **Preview migration SQL** to prepare statements that
bring the target toward the source. Under **Tables to include**, choose which
tables to include in the SQL preview and review. Codeyard verifies that supported columns
can be appended to an existing standalone table while its existing columns
and other relevant definitions match. PostgreSQL `NUMERIC` and
`TIMESTAMP` with or without a time zone retain their declared precision. MySQL
and MariaDB retain the precision of supported `DECIMAL`, `DATETIME` and
`TIMESTAMP` columns. Numeric types also retain their scale.

A new `NOT NULL` column with a supported signed integer type can have a
verified, in-range constant integer default. Existing rows receive that value
in the new column. Future inserts may omit the column to use the same default.
Expressions, unsigned types, and unverified definitions remain under **Manual
review**. PostgreSQL 18 requires the standard implicit `NOT NULL` constraint
name for this preview. [PostgreSQL adding a column](https://www.postgresql.org/docs/17/ddl-alter.html#DDL-ALTER-ADDING-A-COLUMN) · [MySQL defaults](https://dev.mysql.com/doc/refman/8.4/en/data-type-defaults.html) · [MariaDB column defaults](https://mariadb.com/docs/server/reference/sql-statements/data-definition/create/create-table)

PostgreSQL, MySQL
and MariaDB can create missing, supported nonunique B-tree indexes on an
otherwise matching table. Codeyard verifies their column order and checks
for names already in use in the target PostgreSQL schema or MySQL/MariaDB table.
Automatic index planning for MySQL and MariaDB covers ASCII index names.
The preview shows remaining changes under **Manual review**. **Copy migration SQL**
copies the reviewed script for the selected target.

For a PostgreSQL comparison between saved profiles, choose **Review changes…**
to verify a plan of up to 50 supported column additions. The review shows the
target profile, endpoint, environment and schema along with the exact SQL.
Choose **Apply schema changes** to execute that plan on an eligible Development
or Staging target. The driver locks the named target tables, rechecks the
reviewed metadata, and applies the changes in one transaction. The review keeps
separate manual items visible. A change to a reviewed table, a revoked write
policy, or enabled DDL event triggers on the target can block the action.
After applying, use **Compare again** to inspect the target. Use the same
read-only comparison to reconcile an unconfirmed commit. [PostgreSQL table locks](https://www.postgresql.org/docs/17/explicit-locking.html)

On direct connections to supported MySQL 8.4 and MariaDB 11.8 servers,
**Review changes…** can prepare up to 50 nullable signed `INT` column additions
across up to eight existing InnoDB tables. Columns are appended in source order
within each table. Use saved source and target profiles on the same server family
and an authorized Development or Staging target. The review shows the qualified
target and one exact `ALTER TABLE` with `ALGORITHM=INSTANT` per table. The driver
verifies each table under a write lock before sending its statement. The target
account needs table inspection, locking and alteration privileges, including
the `PROCESS` privilege for the InnoDB table identity. The compared profiles
need schema-wide `SELECT` and `TRIGGER` visibility on the inspected tables.

Each statement commits independently. The plan stops at the first rejected,
cancelled, or unconfirmed step. The result shows which tables were applied,
where processing stopped, and which tables were never attempted. The most
recent run for this destination is recorded locally as each step starts and
finishes. After reopening Codeyard, comparing the same destination shows that
run. An interrupted step can appear as an unconfirmed commit. Use **Compare
again** to inspect the current target before reviewing a new plan. Any further
write requires a new approval. [MySQL ALTER TABLE](https://dev.mysql.com/doc/refman/8.4/en/alter-table.html) · [MariaDB INSTANT operations](https://mariadb.com/docs/server/server-usage/storage-engines/innodb/innodb-online-ddl/innodb-online-ddl-operations-with-the-instant-alter-algorithm)

PostgreSQL scripts wrap the changes in one transaction. Index creation blocks
writes on the affected tables until the transaction ends. MySQL and MariaDB
group index additions for each InnoDB table into one `ALTER TABLE`. Separate
statements can commit independently. [PostgreSQL CREATE INDEX](https://www.postgresql.org/docs/17/sql-createindex.html) · [MySQL atomic DDL](https://dev.mysql.com/doc/refman/8.4/en/atomic-ddl.html) · [MariaDB ALTER TABLE](https://mariadb.com/docs/server/reference/sql-statements/data-definition/alter/alter-table)

Choose **Data actions… → Compare data…** in the Data tab to compare its table with a table
on another saved connection for the same engine. Each table needs the same
declared primary key in the same key order, and matching column names and
types. Other columns can appear in a different order. The comparison reads
the visible rows independently on each connection, across all table pages
and regardless of Data tab filters.

Filter the report by rows present only in the source, only in the target,
or changed on both sides. Select a row to review its key and cell differences.
For a selected row transfer, the review shows the parameterized SQL the driver
will use. Codeyard reads the selected rows again when preparing that review.
For a snapshot comparison, counts cover all visible rows. The detail preview can shorten
values and omit rows or cells. Codeyard compares the full supported values,
including SQL NULL, empty text, decimals, and binary data. **Back to table**
returns to the same table and filters.

This read-only comparison supports ordinary PostgreSQL tables without active
row security and MySQL or MariaDB tables using InnoDB. Each snapshot allows
up to 10,000 rows, 128 columns, and 1 MiB per value, with additional total
size and time limits. When a snapshot exceeds its budget, Codeyard tries a
paged comparison if every primary-key part uses a supported type.
PostgreSQL supports `SMALLINT`, `INTEGER`, `BIGINT`, and `UUID` key parts
using its built-in ascending B-tree primary-key ordering. MySQL and
MariaDB also support unsigned `TINYINT`, `SMALLINT`, `MEDIUMINT`, `INT`, and
`BIGINT` key parts. Codeyard preserves the full `BIGINT UNSIGNED` range through
`18446744073709551615` and displays these values as exact decimal text. Paged
comparisons require primary-key columns without `ZEROFILL`. The comparison reports
counts and a sample of primary keys. Each side stops
at its initial highest key. A page uses a separate read transaction and
holds up to 1,024 rows. If a wide page reaches the byte limit or takes
too long, the scan switches to smaller pages for that table. Concurrent changes within the
captured range can affect the result. A changed column
layout stops the scan. Cancel uses the same operation control as snapshot
comparison.

When both connections are saved and the target is **Development** or
**Staging**, highlight a source-only or changed row and choose **Select row
for transfer**. Press Space in the row list to toggle the same selection.
Select up to 50 rows per batch. **Review selected rows** shows the two table
scopes, the selected primary keys, and the planned operations. In a narrow
comparison it appears in the title bar beside **Back to table**. In a paged
comparison, verified table layouts enable inserts and updates. Codeyard looks
up the selected keys directly and verifies their current values before applying
the reviewed group. In a snapshot comparison, Codeyard checks the target's
eligibility for deletion before offering **Select target row to delete**.
When that check fails, the report explains that target-only rows will be
kept. Eligible rows can be selected for deletion. The review lists the full
key and the final action shows how many target rows it will delete.

**Apply selected rows** rechecks the saved profiles, table layouts, and full
selected row values. It writes to the target in a single transaction. A
changed row or a new target row with the selected key stops the batch.
If the target cannot confirm the commit, use **Compare again** to inspect
the current data. Codeyard only reads the two tables when comparing again.

For transfers from a paged comparison, Codeyard saves a private recovery record
before writing. It contains digests of the scope, keys, expected revisions, and
the target's saved TLS trust.
After restarting, compare the same target table again. Codeyard reads the
recorded keys together and clears the record when the original target trust and
every expected target revision match.
The comparison reports that the expected rows are present. If verification
remains pending, use **Compare again** for another read or **Review recovery
record** to clear the record after inspecting the target. A subsequent
transfer requires a fresh comparison and approval.

For a paged comparison with 51 to 50,000 eligible inserts and updates, choose
**Review transfer job** to transfer the whole set, including rows beyond the
visible preview. The review shows the exact saved connections and tables, the
counts, and the number of groups. Each group commits independently in primary
key order. **Pause after current group** lets the active transaction finish
before leaving the job at its last saved checkpoint.

After reopening Codeyard, choose **Database connections → Transfer jobs** and
select the job. The list shows the two tables, the checkpoint count, and any
pending verification. **Open saved transfer** reconnects to the exact saved
source and target and asks for passwords if needed. It opens a read-only
comparison before offering continuation. A transfer that is already in use can
be inspected from the list. Refresh the list when the active operation finishes.
The local job stores profile identifiers, table names, scope and group digests,
and the confirmed group count.
Codeyard verifies the remaining groups against the saved review. An interrupted
group advances the checkpoint when all expected target revisions are present.
If the target still matches every previous revision, the checkpoint stays in
place and **Continue transfer** becomes available after checking the remaining
plan. A mixed result or layout change leaves the job waiting for verification.
Use **Review job removal** after checking the target if you need to discard the
saved plan. Confirmed changes stay in the database. An older record with no
table names can be linked to its saved connections by comparing the original
tables once. A job covers its reviewed rows, so run a fresh comparison when
you need to review subsequent changes.

For a selected deletion, Codeyard checks the full target row and verifies
the source key is absent again just before the target commit. Each database
has its own transaction, and the source can change after that final check.
On PostgreSQL, incoming foreign keys with `ON DELETE CASCADE`, `SET NULL` or
`SET DEFAULT` prevent selection. A new dependency after review blocks the
batch under the target write lock.

Oracle MySQL 8.4 supports selected deletions on InnoDB targets with no
incoming foreign keys. The target account uses `PROCESS` to inspect the
server-wide InnoDB inventory. The target database and table names can contain
ASCII letters, digits, and underscores. Codeyard checks the inventory during
comparison and again under the target transaction's locks. A change after
review stops the whole batch. A batch with only
inserts and updates uses its regular table grants. MariaDB supports selected
inserts and updates. Rows exclusive to its target appear in the comparison
with deletion unavailable. [MySQL foreign-key inventory](https://dev.mysql.com/doc/refman/8.4/en/information-schema-innodb-foreign-table.html)

The target must support transactional writes and expose enough metadata to
verify the operation. MySQL and MariaDB require a direct `TRIGGER` grant for
that inspection. Targets with triggers or generated columns, and updates
that can cascade, are rejected. MySQL and MariaDB updates also exclude
indexed columns and tables with automatic `ON UPDATE` values. Explicit
`AUTO_INCREMENT` keys may advance the engine's counter even when the row
transaction rolls back.

Switch to **SQL** to run the read-only statement at the cursor or a single
selected statement. PostgreSQL suggestions use schemas, aliases and the connection's
search path. MySQL and MariaDB suggestions use the selected database and
backtick quoting. In a correlated subquery, type an outer alias followed by a dot
to suggest its columns. Use Ctrl+Space to open suggestions and Tab to accept one.
**Explain query** shows an estimated plan. **Cancel query** stops work and
keeps the last successful preview, as does a failed statement. SQL previews
show up to 200 rows and 32 columns. Switching between **Data** and **SQL**
keeps the SQL draft and preview for that connection.
**Query history…** lists the last 50 unique successful queries in the current
session. Copy a query or explicitly load it into the editor. The history saves
the exact text that ran, including when you ran a selection. Loading a query
keeps the previous result visible until you run another query.

On a saved PostgreSQL, MySQL, or MariaDB **Development** or **Staging**
connection, choose **Review write…** for a supported data change. The
review shows the exact statement or selection, its target database and
table, the connection environment, and the number of directly affected
rows. Confirm the reviewed statement to run it as one transaction. If the
SQL, saved connection, or matched rows change before confirmation, review
the new state before applying.

Use one schema-qualified `INSERT`, `UPDATE`, or `DELETE`. An insert
specifies a single literal row and all primary key fields. Updates use
literal assignments. Updates and deletes require a `WHERE` clause using
literal equality, `IS NULL`, or `IS NOT NULL` predicates joined with `AND`. A review can
cover up to 50 rows. The table must pass the engine's transactional write
checks. Foreign keys can apply a MySQL or MariaDB delete to related rows.
On an endpoint classified by a V2 managed write policy, Codeyard blocks
MariaDB deletes because concurrent incoming foreign-key definitions can
change their scope. If commit is unconfirmed, check affected rows before
reviewing and running the statement again.

Choose **Data actions… → Export…** in a server Data tab or **Export…** above a
query result to save a new CSV or JSON Lines file. In a Data tab, the export includes all rows matching the current filters
in the selected sort order, across pages. In an SQL tab, it re-runs the
single read-only statement or selection behind the displayed result. Supported
statements include `SELECT`, `WITH`, `VALUES` and `SHOW`. Query plans have no
export action. **Cancel export** discards the unfinished file. Existing files
are preserved.

The server export limit is 100,000 rows, 512 columns, 128 MiB and 90 seconds.
Use JSON Lines for binary fields, which use base64 in a `$binary` field.
Decimals retain their precision in the file. Give duplicate result columns
distinct aliases for JSON Lines. Server CSV uses `\N` for SQL NULL and `\E`
for empty text. It prefixes text that could be interpreted as a spreadsheet
formula with an apostrophe.

If the PostgreSQL target table still needs to be created, open the source SQLite
table and choose **Structure → PostgreSQL table draft**. Set the target schema
and table name, review the generated `CREATE TABLE`, then use **Copy SQL**.
Review defaults, constraints, indexes and triggers before creating the target.
The draft shows which columns need a manual definition.

To copy a SQLite table to PostgreSQL, open the destination table in a saved
**Development** or **Staging** connection and choose **Data actions… → Transfer
from SQLite…**. Select the SQLite file and source table. Review the columns,
destination types, row count and sample before confirming. The transfer supports
up to 10,000 rows and 16 MiB of encoded source data. A matching destination
shows zero changes. If a populated destination contains different values or a
different number of duplicate rows, Codeyard stops the transfer.

On an eligible table in a saved **Development** or **Staging** connection,
choose **Data actions… → Import…** and select a UTF-8 `.csv` or `.jsonl` file. Match each source
field to a destination column or skip it. Fields with exact names are matched
initially. Unmapped destination columns use their database defaults. **Review
rows** validates the full file and shows a sample before the final confirmation.
The app captures the file when selected. Choose it again to include later edits
to the file.

Confirm **Import reviewed rows** to insert the reviewed rows in one transaction.
A rejected row rolls back the batch. Codeyard verifies the saved profile and
the destination schema before writing. If the commit cannot be confirmed, check
the affected rows before retrying. Imports accept up to 16 MiB and 10,000 rows.
CSV uses `\N` for SQL NULL and `\E` or a blank field for empty text. Use JSON
Lines for binary fields. MySQL and MariaDB require an InnoDB table with no
triggers and a direct `TRIGGER` grant for metadata visibility. For PostgreSQL,
the account also needs permission to lock the table against concurrent schema
changes.

Codeyard exports MySQL and MariaDB `TIMESTAMP` values in UTC when the source
session uses an explicit fixed time zone such as `+00:00`. A destination with
an explicit fixed time zone can import these values and preserve the instant.
Set **Session time zone…** under **Database connection security** when creating
a MySQL or MariaDB connection. To edit a saved profile, disconnect and choose
**Database connections… → Change saved session time zone…**. Enter a fixed
offset or leave the field blank to use the server default. The setting applies
to Codeyard's sessions for that profile. For older files whose timestamps omit
a UTC offset, use the same time zone on both connections. `DATETIME` keeps its
calendar date and clock time.
[MySQL temporal types](https://dev.mysql.com/doc/refman/8.4/en/datetime.html) · [MariaDB timestamps](https://mariadb.com/docs/server/reference/data-types/date-and-time-data-types/timestamp)

Use **Save connection…** while connected to keep the connection profile for
next time. Codeyard stores the password in the system credential store and
keeps up to 32 saved profiles. Choose its environment when saving. Choose
**Database connections…** to reconnect or remove a saved profile. Saved profiles
also appear on the Database Manager landing screen.

Use **Export connection template…** from **Database connections…** to save a
shareable `.codeyard-connection.json` file. It contains the connection name,
server address, database, user, and suggested environment. It includes the
SSH alias and MySQL or MariaDB session offset when configured. Passwords, TLS
certificates, private keys, and local profile IDs stay with each installation.

Choose **Import connection template…** to review the address and SSH route.
Select the local SSH alias and TLS trust, name the profile, and choose its
environment. **Unclassified** is the default. Development and Staging allow
reviewed writes. Import saves a new local profile, and connecting starts a
separate credential prompt. Direct profiles use the original V1 template
format. SSH routes use V2.

If an administrator deploys a database write policy, the connection header
shows when the policy blocks writes for the selected environment. Review
and confirmation controls use the current policy. The app rechecks
permission when it starts a write and the companion checks again before
executing and committing. A centrally assigned environment appears as
managed in the connection header. Under endpoint rules, the saved profile
must agree with the managed environment for writes. See [Managed database write policy](database-policy.md#managed-database-write-policy)
for deployment details.

Choose **Write audit history…** from **Database connections…** to review
approved native server write attempts. The local history covers staged row
edits, imports, reviewed SQL writes, schema applications, selected-row transfers,
and server restores. Each entry
records the operation ID, timestamps, engine, requested environment,
endpoint fingerprint, and outcome. Select an entry to see its details or
copy its JSON.

When an administrator configures [managed database audit delivery](database-audit-delivery.md),
Codeyard requires a receipt from the collector before starting a reviewed
server write. The history shows the latest delivery status. Open it again to
retry pending events after a connection interruption.

Use **Filter audit events…** to combine operation, outcome, and environment
filters. Typing in the history picker searches the event labels within those
filters. **Export matching events as JSON Lines…** saves the resulting list,
including matches below the visible area, in picker order. Each line contains
one audit record. Choose a new filename on a filesystem that supports private
files. The filter stays selected after the save dialog closes.

Codeyard saves an attempt before starting the write. The history distinguishes
applied writes, policy denials, rejected writes, attempts that did not start,
and unconfirmed commits. An entry can remain
unfinished after an interrupted run. Audit storage must be available before a
write can start. The local history keeps up to 256 entries and rotates
completed entries. Passwords, SQL statements, row values, raw database
errors, and connection names stay outside the journal.

Codeyard migrates existing local history into a snapshot authenticated with a
private local key. It verifies the snapshot before showing history or starting
a reviewed write. Changed records, a missing snapshot, or a missing key in an
initialized journal stop those actions. JSON Lines is a plain export of the
verified view. Restoring a complete earlier copy of the local state, including
its key and audit metadata, is outside the local integrity check.

**Saved queries…** saves the full current SQL draft under a name, including
SQL Server drafts. Reopen it in a new SQL tab, rename it, update it from a draft,
or remove it. Opening a saved query leaves its new tab ready for editing and
execution. The saved draft keeps its placeholders. The parameter form asks for
values when you run the query. Queries are stored
locally by saved profile, connection settings and client certificate identity
for ad hoc connections, or the canonical SQLite file path. If the SQLite file
changes identity while the menu is open, reopen the database before using the
saved queries. Older ad hoc certificate entries remain in their original
library scope. The per-database limit is 64 queries of up to 128 KiB each.

For a local database, choose **SQLite backup and restore…** from **Database
connections…**. **Back up the open SQLite database…** takes an online copy,
including committed writes in the WAL. **Restore a SQLite backup…** verifies
the selected backup and saves it as a new SQLite file. The existing database
stays open while you choose the backup and destination. Both operations check
database integrity and foreign keys before publishing the result and require
an unused filename. Use **Open local SQLite…** to inspect the restored file.

On a direct PostgreSQL TLS connection, choose **Back up PostgreSQL
database…** from **Database connections…**. Codeyard uses the installed
`pg_dump` and `pg_restore` tools to create and decode a custom `.dump` archive
before publishing it to a new file. PostgreSQL recovery discovers installed
tools on macOS, Linux, and Windows. On macOS and Linux, using the system trust
store requires PostgreSQL 16 or later client tools. Add the issuer’s CA
certificate to the connection profile when using older client tools or
running on Windows. Archives are limited to
512 MiB and each backup or restore step has a five-minute tool budget.

To restore, connect using a saved **Development** or **Staging** maintenance
profile and a dedicated PostgreSQL login with `CREATEDB` and without elevated
role privileges. Choose **Restore PostgreSQL backup…**, select an archive
from a trusted source, and enter a fresh database name. A managed endpoint
policy must allow both the maintenance database and the new destination for
the same environment. Review the destination and archive, then confirm.
Codeyard creates the database first, then restores its contents in one transaction. PostgreSQL
executes statements supplied by the archive. Use archives from sources you
trust. [PostgreSQL restore documentation](https://www.postgresql.org/docs/17/app-pgrestore.html)

The new database starts with `PUBLIC` access revoked and a one-connection
limit. Ownership and grants from the archive are excluded. The maintenance
login owns the restored database. If creation succeeds and the restore fails,
the new database may remain and the audit history records that partial outcome
when Codeyard can verify it. Check the database state before retrying an
unconfirmed restore. Codeyard verifies the destination identity and readable
catalog after a successful restore.

For **MySQL 8.4** and **MariaDB 11.8**, choose **Back up MySQL / MariaDB
database…** from **Database connections…**. Use a direct connection to one
server with a configured CA certificate and matching vendor client tools on
macOS, Linux, or Windows. Codeyard takes an InnoDB snapshot while holding the vendor's
DDL fence. The backup account needs direct schema grants for `SELECT`,
`TRIGGER`, `EVENT` and `EXECUTE` so Codeyard can check the catalog. It also
needs `BACKUP_ADMIN` on MySQL or `RELOAD` on MariaDB for the backup lock.
[MySQL backup lock](https://dev.mysql.com/doc/refman/8.4/en/lock-instance-for-backup.html) · [MariaDB backup stages](https://mariadb.com/docs/server/reference/sql-statements/administrative-sql-statements/backup-commands/backup-stage)

On macOS, install the Homebrew formula that matches the server. `mysql@8.4`
provides `mysql` and `mysqldump`, and `mariadb@11.8` provides `mariadb`
and `mariadb-dump`. Keep both executables from the same installation.
[Homebrew mysql@8.4](https://formulae.brew.sh/formula/mysql@8.4) · [Homebrew mariadb@11.8](https://formulae.brew.sh/formula/mariadb@11.8)

On Windows, install the vendor clients in the protected system Program Files
directory. Codeyard looks for the executables in the following `bin` directories.

| Engine | Directory under Program Files | Client pair |
| --- | --- | --- |
| PostgreSQL | `PostgreSQL\<major>\bin` | `pg_dump.exe` and `pg_restore.exe` |
| MySQL 8.4 | `MySQL\MySQL Server 8.4\bin` | `mysqldump.exe` and `mysql.exe` |
| MariaDB 11.8 | `MariaDB 11.8\bin` | `mariadb-dump.exe` and `mariadb.exe` |

Each pair must come from the same installation. The bundled database driver’s
`--check-database-recovery-tools` command reports availability for each engine
without requesting a database login. [PostgreSQL Windows installers](https://www.postgresql.org/download/windows/) · [MySQL Windows installation layout](https://dev.mysql.com/doc/refman/8.4/en/windows-installation.html) · [MariaDB Windows installers](https://mariadb.com/docs/server/server-management/install-and-upgrade-mariadb/installing-mariadb/binary-packages/installing-mariadb-msi-packages-on-windows)

On Windows, recovery holds an exclusive lease for its private working
directory. Codeyard negotiates a Windows cancellation signal before sending a
backup or restore request. Cancellation gives the companion time to stop its
work and remove private files. If the companion does not exit during that wait,
Codeyard stops it. The next recovery operation or client-tools check can clear
verified abandoned runs. Cleanup requires the run's lease and checks each
file before removing it.

Codeyard saves a `.cydb` archive for the matching engine family. The initial
scope covers verified InnoDB tables and in-database foreign keys. Codeyard
rejects unsupported table definitions, views, routines, triggers, events,
and external references when preparing the backup.

To restore, select **Restore MySQL / MariaDB backup…** on a saved Development
or Staging maintenance connection. Give the dedicated login direct `SELECT`
on the maintenance database and `CREATE`, `INSERT`, `SELECT`, `ALTER`, and
`REFERENCES` on the exact new destination. Use a destination name that starts
with a lowercase letter and contains only lowercase letters and digits.
The management policy must allow both databases for the same environment.

Review the destination and archive before confirming. The bundled database
driver restores the archive directly over the database connection. It creates
the tables, loads the rows in an InnoDB transaction, and installs the foreign
keys with validation enabled. The engines commit schema changes separately.
If a later step fails, inspect the new database and the audit outcome before
retrying with a new destination.

Open **Database jobs…** from **Database connections…** to browse scheduled
backups and saved transfers together. Each job shows its state and last recorded
attempt and success. A saved transfer also shows its confirmed group count and
can reopen from its saved checkpoint. Earlier records may have no recorded time.
Open **Recovery jobs…** from **Database connections…** to set up a recurring
backup. Choose a local SQLite file or a saved direct server connection, an
existing backup folder, and a daily or weekly interval. Codeyard uses fixed
24-hour or 7-day intervals and displays the next run in UTC. The Database
Manager module must be enabled when a run starts.

Select a job to run it now, pause or resume it, change its frequency or
folder, or remove its schedule. **Run backup now** makes an enabled job due
immediately. The worker starts it when the recovery lock becomes available.
On startup an overdue job runs once, then resumes its normal interval. A single execution
lock covers manual recovery and scheduled backups across Codeyard instances.

New SQLite backup jobs are bound to the file selected when you create the job.
If a different file replaces it at the same path, the run fails without writing
an archive. Open the job and choose **Reselect SQLite source…** to approve the
replacement or select a different file. Reselecting keeps the job's history,
backup folder, frequency, and paused or enabled state. Older SQLite jobs marked
**Follows file path** still back up whichever file is at that path until you
reselect their source.

On macOS and Windows, open **Background scheduling…** under **Recovery jobs**
and choose **Enable background scheduling** to let the operating system
start due backups while Codeyard is closed and you are signed in. Use the same
menu to check the registration, repair it after moving Codeyard, or disable it.
Codeyard uses a per-user LaunchAgent on macOS and an interactive user task on
Windows. [Apple LaunchAgents](https://developer.apple.com/library/archive/documentation/MacOSX/Conceptual/BPSystemStartup/Chapters/CreatingLaunchdJobs.html) · [Windows task logon types](https://learn.microsoft.com/en-us/windows/win32/taskschd/taskfolder-registertaskdefinition)

For Windows background registration, use installation and override paths
without `%` characters. Task Scheduler treats this syntax as an environment
variable reference in executable paths and arguments. [Windows Exec action](https://learn.microsoft.com/en-us/windows/win32/taskschd/taskschedulerschema-exec-actiongroup-element)

The background process uses the active settings profile and its database
module setting. For a one-time check, run `codeyard --run-database-backups`.
Optional `--state-dir` and `--config-dir` take absolute directories. Exit
code 0 covers successful runs and an empty or disabled queue. Exit code 1
indicates a run or storage failure. Invalid flags return exit code 2.

To check the installed server database companion, run
`codeyard --check-database-driver`. It exits with code 0 when compatible,
or code 1 with a diagnostic for a missing or incompatible companion. The
check uses the driver alongside the Codeyard executable and opens no database
connection. Update or reinstall the complete Codeyard package if the check fails.

Scheduled server backups use the saved connection's system credential and
its approved endpoint and TLS settings. A background run records a failure
if the credentials are unavailable without a prompt. Set up a new job when that scope
changes. Scheduled archives use unique filenames in the selected folder.
Codeyard posts a notification for a completed or failed scheduled backup
while the app is open. Background results are recorded in the same history.
**Recovery run history…** shows recent manual and scheduled runs, timestamps,
outcomes, and the filename of a completed scheduled backup. Open a failed
scheduled run to see the stage and recorded reason. Earlier runs may show
that the reason was not recorded. A run abandoned
by an interrupted process is marked **Interrupted** when Codeyard can
reacquire the lock. The local catalog holds up to 64 definitions and 256
runs. For each saved job it keeps the latest attempt and the latest
successful backup when older records rotate out. Open a job to see both
outcomes and its recorded backup filename. **Job run history…** shows runs for
that job. The filename identifies the recorded run, including when the job's
backup folder has since changed. The catalog stores no credentials, SQL, or
database row values.

In a saved PostgreSQL, MySQL or MariaDB **Development** or **Staging**
connection, open a table and choose **Edit data**. PostgreSQL enables staged
editing for the session. MySQL and MariaDB verify and enable each table
individually. Use an InnoDB table without triggers and an account with the
required read and write privileges and a direct `TRIGGER` grant on the table
or database. PostgreSQL, MySQL and MariaDB use a primary key to identify rows
for updates and deletes. Choose **Edit cell…** and enter the replacement value,
or deliberately choose **Stage SQL NULL**.
Use **Insert row…** to set selected column values. Omitted columns use their
database defaults. An explicit SQL NULL and an empty text value are separate
choices. **Delete row…** requires a primary key and a complete row preview.
Review up to 50 staged changes together, including before and after values,
parameterized SQL and row guards, then choose **Apply changes** to apply
the batch in one transaction. The driver checks the current table, row keys and
original values before writing. In MySQL and MariaDB, foreign key cascades may
affect related rows in the same transaction.
You can switch tabs while edits are staged. Apply or discard them before
closing their data tab, changing its filters or page, or disconnecting.
Production and unclassified connections stay read-only. The SQL editor stays
read-only in every environment. If the commit outcome is uncertain, reload the
table and compare the affected rows with the preserved review before clearing
the batch and editing again.

**Disconnect** clears the active credentials and returns to the
local database workspace. To install the companion driver beside a local
development build, run `bash scripts/build-database-driver.sh target/debug` with
the Go version pinned in the release workflow and a C compiler available.

Data tabs show up to 100 rows per page. **Filter…** searches for literal text in
the selected column, with SQLite's ASCII case-insensitive matching. Select a
column header to cycle its sort direction. Filters and sorting apply before
paging. Changes to the file can shift rows between pages, and views may have
ties in their ordering. **Copy shown rows as CSV** copies the currently loaded rows
and visible columns, with an empty field for NULL and the full text of a long
value when it is loaded; the status says when more rows exist that were not
copied and how many values were clipped. **Cancel query** stops a running SQL statement and keeps
the previous successful results.

For a writable SQLite file, choose **Edit data** in a table's data tab to
enable staged changes. Double-click a cell or press F2 on the selected cell to
edit its current value. Press Enter to stage a single-line value or Escape to
cancel editing. For a multiline value, use **Stage value** in the table toolbar.
Use **Edit cell…** to choose a different value type. **Insert row…** and
**Delete row…** also prepare changes for **Review changes**. Use **Hex BLOB**
for binary values up to 64 KiB. For an insert, omit a column to use
its default or choose **SQL NULL** when it accepts NULL. Rows need a declared,
non-NULL primary key for updates and
deletes. A delete requires a complete row. Tables without a primary key can
accept staged inserts.

For long SQLite text or BLOB updates, **Review changes** shows the first
different character or byte, counted from 1. **Inspect full values** opens both
values on the page containing that difference. Use Left and Right to page
through them, Home and End to reach either end, and **Go to first difference**
to return. Escape brings you back to the review.

**Apply changes** uses a single transaction. SQLite rechecks the file,
table schema, and exact stored values before writing. Codeyard refuses
tables with triggers or incoming foreign-key actions that could change
additional rows. If another client changes an affected value, the transaction rolls back. The
conflict panel shows the original value, the current database value, and your draft.
Choose **Use database value** to remove just that change, or **Keep my change
for review** to stage it against the value shown. Review and apply again.
If the row disappeared, you can remove that change and continue with the others. Other data and SQL tabs remain available while a
draft is staged. Apply or discard edits before closing their tab or opening
another database file. The SQL editor continues to run read-only statements.

Choose **Data actions… → Import…** in a writable SQLite table to map a UTF-8 `.csv` or `.jsonl`
file to its columns. Match source fields to destination columns, review a
sample of the validated rows, and confirm the insert. Matching names are
mapped initially. Default values and generated columns use SQLite's table
definition. `\N` means SQL NULL in CSV. `\E` and blank CSV fields mean empty
text. Use JSON Lines for BLOB values. Numeric values that would lose precision
in the destination are rejected during review.

SQLite verifies the same database file and table structure throughout the
review. Codeyard accepts up to 16 MiB and 10,000 data rows, applies a reviewed
batch in one transaction, and rolls back the batch if any row is rejected.
Insert conflicts abort the import, including on tables with a default replace
policy. The destination must support durable writes and have no triggers.

Use **Structure** in a data tab to inspect columns, indexes, foreign keys,
triggers and the stored SQL definition. **Copy definition** copies the
relation's complete definition. **Show data** returns to the previous table
page with its browse options. Sections in the structure view display up to 128
entries and show the total when there are more.
Open **ER diagram** in Structure to see the selected table's foreign-key
relationships, including links from other tables in the file.

Click a result cell to select it and use **Inspect cell** or Enter to open the
inspector. Arrow keys move between cells, and Escape closes the inspector.
Inspection uses the original result. A clipped text or binary value can be
copied in full when it fits the 64 KiB per-cell and 1 MiB per-result retention
limits. Binary values copy as hex. The inspector labels incomplete values as
previews. Plain-text copies show embedded NUL characters as `␀`.
⌘C (Ctrl+C) copies the selected cell. The status says when the copy is only a
preview, and a NULL cell copies an empty value, so a spreadsheet pastes a blank cell.

**Export…** writes all rows matching the current data tab filter and preserves
the sort order. For a query result, it re-runs the statement that produced
the result. Choose a new CSV or JSON Lines file. Existing files are preserved.
Cancel an active export to discard the incomplete file.
Each export is limited to 100,000 rows, 512 columns, 128 MiB and 90 seconds.
Use JSON Lines for binary SQLite values, which are encoded as base64 in a
`$binary` field. Give duplicate query columns distinct aliases for JSON Lines.

Use **Explain query** to see SQLite's estimated plan without executing the
statement. The plan and query results stay available in the same tab.
Open **SQL actions…** in the SQLite editor for **Format SQL** and **SQL history**.
Formatting changes the draft in one undoable edit. The history holds
the last 50 unique successful queries for the open database in memory. Each entry
shows the whole statement on one line, with its start and end when it is long, and
how many lines it has. Pick an entry to open a new SQL tab with that text, then run it when ready.
To copy the full statement, including its original line breaks, choose
**SQL actions… → Copy from SQL history…** and select a query. This works even
when all eight SQL tabs are open and leaves your current draft and results intact.

