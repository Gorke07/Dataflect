//! Connection setup and lifecycle for the native PostgreSQL workspace.

use std::io::Read;

#[path = "workbench_database_connection_form.rs"]
mod connection_form;

use database::Preview;

use super::*;
use crate::database_sql_completion::{PostgresCompletion, PostgresCompletionRelation};
use crate::picker::InputKind;

#[path = "workbench_database_postgres_audit.rs"]
mod audit;
#[path = "workbench_database_postgres_audit_delivery.rs"]
mod audit_delivery;
#[path = "workbench_database_postgres_audit_enrollment.rs"]
pub(super) mod audit_enrollment;
#[path = "workbench_database_postgres_audit_heartbeat.rs"]
pub(super) mod audit_heartbeat;
#[cfg(test)]
#[path = "workbench_database_postgres_audit_tests.rs"]
mod audit_tests;
#[path = "workbench_database_postgres_audit_ui.rs"]
mod audit_ui;
#[path = "workbench_database_postgres_backup.rs"]
mod backup;
#[path = "workbench_database_postgres_client_check.rs"]
pub(crate) mod client_check;
#[path = "workbench_database_postgres_client_identity_ui.rs"]
mod client_identity_ui;
#[path = "workbench_database_postgres_data_compare_model.rs"]
mod data_compare_model;
#[path = "workbench_database_device_file.rs"]
mod device_file;
#[path = "workbench_database_postgres_draft_cache.rs"]
mod draft_cache;
#[path = "workbench_database_postgres_driver.rs"]
mod driver;
#[path = "workbench_database_postgres_duckdb_file.rs"]
mod duckdb_file;
#[path = "workbench_database_postgres_edit.rs"]
mod edit;
#[path = "workbench_database_jobs_ui.rs"]
mod jobs_ui;
#[path = "workbench_database_objects.rs"]
mod objects;
#[path = "workbench_database_postgres_password.rs"]
mod password;
#[path = "workbench_database_postgres_policy.rs"]
mod policy;
#[cfg(test)]
#[path = "workbench_database_postgres_policy_tests.rs"]
mod policy_tests;
#[path = "workbench_database_postgres_browse.rs"]
pub(super) mod postgres_browse;
#[path = "workbench_database_postgres_profiles.rs"]
mod profiles;
#[path = "workbench_database_postgres_recovery_headless.rs"]
pub(super) mod recovery_headless;
#[path = "workbench_database_postgres_recovery_jobs_ui.rs"]
mod recovery_jobs_ui;
#[path = "workbench_database_postgres_recovery_runner.rs"]
pub(super) mod recovery_runner;
#[cfg(test)]
#[path = "workbench_database_recovery_schedule_tests.rs"]
mod recovery_schedule_tests;
#[path = "workbench_database_postgres_export.rs"]
mod remote_export;
#[path = "workbench_database_postgres_import.rs"]
mod remote_import;
#[path = "workbench_database_postgres_restore.rs"]
mod restore;
#[path = "workbench_database_postgres_saved.rs"]
mod saved;
#[cfg(all(test, unix))]
#[path = "workbench_database_postgres_saved_login_tests.rs"]
mod saved_login_tests;
#[path = "workbench_database_postgres_saved_tls.rs"]
mod saved_tls;
#[cfg(test)]
#[path = "workbench_database_postgres_saved_tls_tests.rs"]
mod saved_tls_tests;
#[path = "workbench_database_postgres_schema_compare.rs"]
mod schema_compare;
#[path = "workbench_database_schema_compare_model.rs"]
mod schema_compare_model;
#[path = "workbench_database_schema_migration_preview.rs"]
mod schema_migration_preview;
#[path = "workbench_database_postgres_schema_refresh.rs"]
mod schema_refresh;
#[path = "workbench_database_postgres_session_activity.rs"]
mod session_activity;
#[path = "workbench_database_postgres_sqlserver_plan.rs"]
mod sqlserver_plan;
#[path = "workbench_database_postgres_status.rs"]
mod status;
#[path = "workbench_database_postgres_structure.rs"]
mod structure;
#[path = "workbench_database_postgres_time_zone.rs"]
mod time_zone;
#[cfg(all(test, unix))]
#[path = "workbench_database_postgres_timescale_tests.rs"]
mod timescale_tests;
#[path = "workbench_database_postgres_transfer_jobs_list.rs"]
mod transfer_jobs_list;
#[path = "workbench_database_postgres_workspace.rs"]
mod workspace;

pub(crate) use policy::{CHECK_DATABASE_WRITE_POLICY_ARG, check_database_write_policy_cli};
use profiles::{Environment, Profile};
use saved::saved_connection_lease_notice;
pub(super) use workspace::display_text;
#[path = "workbench_database_postgres_ssh.rs"]
mod ssh;
#[path = "workbench_database_postgres_ssh_host_keys.rs"]
mod ssh_host_keys;

#[cfg(test)]
#[path = "workbench_database_postgres_ssh_tests.rs"]
mod ssh_tests;

#[path = "workbench_database_postgres_profile_sharing.rs"]
mod profile_sharing;
#[path = "workbench_database_postgres_profile_template.rs"]
mod profile_template;

#[cfg(test)]
#[path = "workbench_database_postgres_profile_template_tests.rs"]
mod profile_template_tests;

use workspace::sql::SqlMode;

const MAX_CA_BYTES: u64 = 32 * 1024;

pub(crate) const CHECK_DATABASE_DRIVER_ARG: &str = "--check-database-driver";

/// Check the installed companion without opening a window or a database connection.
pub(crate) fn check_database_driver_cli(mut args: impl Iterator<Item = std::ffi::OsString>) -> i32 {
    if args.next().is_some() {
        eprintln!("usage: dataflect {CHECK_DATABASE_DRIVER_ARG}");
        return 2;
    }
    match driver::check_compatibility() {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("{error}");
            1
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
enum Engine {
    #[default]
    Postgres,
    Mysql,
    SqlServer,
    /// CockroachDB, over the PostgreSQL wire protocol. It has a read-only workspace: browsing, structure,
    /// relationships, queries, plans and exports. Every write, recovery, import, transfer and comparison path is
    /// refused for it, in the companion and here (`validate_wire`).
    Cockroach,
    /// ClickHouse, over its HTTPS interface. It has a read-only workspace: browsing, structure, queries, plans and
    /// exports; it has no foreign keys, so no relationships. Every other path is refused for it, in the companion and
    /// here (`validate_wire`).
    #[serde(rename = "clickhouse")]
    ClickHouse,
    /// DuckDB, a local database file the companion opens read-only. It has a read-only workspace: browsing, structure,
    /// queries, plans and exports; the companion does not read its foreign keys, so no relationships. It has no server:
    /// no host, port, password, TLS, SSH or saved profile. Every other path is refused for it, in the companion and
    /// here (`validate_wire`).
    #[serde(rename = "duckdb")]
    DuckDb,
    /// Redis, over RESP3 with verified TLS. It is not relational: logical databases stand in for schemas and keys for
    /// objects (`docs/design/2026-12-22-redis.md`). It has a read-only workspace: listing and searching keys, a key's
    /// value page by page, its structure, a console of allowlisted read commands, and exports. It has no SQL, plans,
    /// relationships, grid filters or sorts. Every other path is refused for it, in the companion and here
    /// (`validate_wire`).
    Redis,
    /// MongoDB, through the companion's official driver with verified TLS. It is not relational: databases stand in
    /// for schemas and collections and views for objects, and a page of documents is a grid whose columns are the
    /// page's top-level fields (`docs/design/2026-12-22-mongodb.md`). It has a read-only workspace: listing and
    /// searching collections, documents page by page with a JSON filter and sorts, their structure, a console of
    /// allowlisted reads with plans, and exports. It has no SQL, relationships or column filters. Every other path is
    /// refused for it, in the companion and here (`validate_wire`).
    #[serde(rename = "mongodb")]
    MongoDb,
}

impl Engine {
    fn recovery_engine(self) -> Option<super::recovery_jobs_store::Engine> {
        match self {
            Self::Postgres => Some(super::recovery_jobs_store::Engine::Postgres),
            Self::Mysql => Some(super::recovery_jobs_store::Engine::Mysql),
            // CockroachDB has its own BACKUP and RESTORE, which pg_dump cannot stand in for.
            Self::SqlServer | Self::Cockroach => None,
            // ClickHouse has its own BACKUP and RESTORE, and the companion only reads it.
            Self::ClickHouse => None,
            // A DuckDB connection is a file the companion only reads; copying the file is its backup.
            Self::DuckDb => None,
            // Redis persists through its own RDB and AOF files, and the companion only reads it.
            Self::Redis => None,
            // MongoDB has its own mongodump and mongorestore, which the companion does not run; it only reads.
            Self::MongoDb => None,
        }
    }

    fn supports_full_workspace(self) -> bool {
        matches!(self, Self::Postgres | Self::Mysql)
    }

    /// Whether the server reads PostgreSQL SQL and catalog shapes: names, relation kinds and the completion catalog
    /// are checked as PostgreSQL's. This says nothing about which operations the engine supports.
    fn speaks_postgres(self) -> bool {
        matches!(self, Self::Postgres | Self::Cockroach)
    }

    /// Whether the engine has foreign keys for the companion to read: the relationships diagram and following a
    /// foreign key are offered only then. ClickHouse, Redis and MongoDB have none, and the companion does not read
    /// DuckDB's.
    fn has_relationships(self) -> bool {
        !matches!(self, Self::ClickHouse | Self::DuckDb | Self::Redis | Self::MongoDb)
    }

    /// Whether the engine holds keys rather than relations: Redis. Its objects are keys with a type, its queries are
    /// console commands rather than SQL, and its grids are a key's value, which the server cannot filter or sort. The
    /// interface hides everything that assumes SQL or columns for it.
    fn is_key_value(self) -> bool {
        self == Self::Redis
    }

    /// Whether the engine holds documents rather than rows: MongoDB. Its queries are console commands rather than SQL,
    /// its grids' columns are the top-level fields of a page, its search box holds a JSON filter document, and it has
    /// no column filters. Unlike Redis it can sort and explain.
    fn is_document(self) -> bool {
        self == Self::MongoDb
    }

    /// Whether the engine's editor is a console of its own rather than SQL: Redis and MongoDB. The notebook, the SQL
    /// catalog, "Open as SQL", SQL inserts and other SQL-shaped paths are hidden for them.
    fn has_console(self) -> bool {
        self.is_key_value() || self.is_document()
    }

    /// Whether the engine reads a local file rather than a server: DuckDB. Such a connection is never saved, and has
    /// no address, password, TLS trust, SSH route or client certificate to ask for.
    fn is_local_file(self) -> bool {
        self == Self::DuckDb
    }

    fn label(self) -> &'static str {
        match self {
            Self::Postgres => "PostgreSQL",
            Self::Mysql => "MySQL / MariaDB",
            Self::SqlServer => "SQL Server",
            Self::Cockroach => "CockroachDB",
            Self::ClickHouse => "ClickHouse",
            Self::DuckDb => "DuckDB",
            Self::Redis => "Redis",
            Self::MongoDb => "MongoDB",
        }
    }

    fn port(self) -> u16 {
        match self {
            Self::Postgres => 5432,
            Self::Mysql => 3306,
            Self::SqlServer => 1433,
            Self::Cockroach => 26257,
            // ClickHouse's HTTPS interface; the companion never speaks its plain HTTP or native ports.
            Self::ClickHouse => 8443,
            // A DuckDB file has no port; its endpoint keeps 0, which no server engine accepts.
            Self::DuckDb => 0,
            // Redis's one port, which the companion reads with TLS (`tls-port`, often moved to 6380 beside a plain
            // 6379; the user changes it then).
            Self::Redis => 6379,
            // mongod's one port; the companion always speaks TLS on it.
            Self::MongoDb => 27017,
        }
    }
}

#[path = "workbench_database_postgres_client_identity.rs"]
mod client_identity;
use client_identity::{MAX_SSH_JUMPS, valid_endpoint_host, valid_ssh_bastion, valid_ssh_jumps};

#[path = "workbench_database_postgres_ssh_password.rs"]
mod ssh_password;

#[path = "workbench_database_postgres_ssh_master.rs"]
pub(super) mod ssh_master;

#[path = "workbench_database_postgres_endpoint.rs"]
mod endpoint;
use endpoint::Endpoint;

#[derive(Default)]
pub(super) struct PostgresPreview {
    connection_form: Option<connection_form::ConnectionForm>,
    saved_connections: saved::SavedConnectionList,
    policy: policy::Policy,
    policy_loading: bool,
    picker: Option<browse::InlinePicker>,
    item_generation: u64,
    work: Option<Work>,
    notice: Option<Notice>,
    pub(super) session: Option<workspace::Session>,
    drafts: drafts::DraftCache<(String, Endpoint)>,
    completion_load: Option<CompletionLoad>,
    completion_note: Option<CompletionNote>,
    schema_report: Option<schema_compare::Report>,
    data_report: Option<schema_compare::data::Report>,
    import: Option<remote_import::Flow>,
    /// The host key the user approved last, so the same key coming back unknown is not offered again.
    approved_host_key: Option<ssh_host_keys::Approved>,
}

struct CompletionLoad {
    _task: gpui::Task<()>,
    cancellation: QueryCancellation,
}

impl Drop for CompletionLoad {
    fn drop(&mut self) {
        self.cancellation.cancel();
    }
}

enum CompletionNote {
    Partial,
    Unavailable,
}

struct Work {
    id: u64,
    kind: WorkKind,
    cancellation: QueryCancellation,
}

#[derive(Clone, Copy)]
enum PasswordOrigin {
    Supplied,
    Entered,
    ConnectionForm,
    /// A local DuckDB file: there is no password, TLS trust or SSH host key, so a failure never asks for one.
    LocalFile,
}

struct ConnectionTarget {
    endpoint: Endpoint,
    ca: Option<String>,
    profile: Option<Profile>,
    lease: Option<profiles::CatalogTransaction>,
}

#[derive(Clone, Copy)]
enum WorkKind {
    Profiles,
    TestingConnection,
    /// Starting a connection's SSH masters, between the server's questions (stage 2 of the SSH password design).
    SigningInSsh,
    Certificate,
    ClientIdentityFiles,
    SshHosts,
    ReadingProfileTemplate,
    ReadingAudit,
    ExportingAudit,
    RecoveryJobs,
    ReadingDatabaseJobs,
    ReadingTransferJobs,
    RemovingTransferJobRecord,
    UpdatingRecoveryService,
    CheckingRecoveryTools,
    BackingUpServer,
    ReviewingServerRestore,
    ApplyingServerRestore,
    ExportingProfileTemplate,
    Credentials,
    Connecting,
    VerifyingPassword,
    SavingPassword,
    VerifyingTlsTrust,
    SavingTlsTrust,
    Reading,
    RefreshingSchema,
    ReadingStructure,
    ReadingSessionActivity,
    ComparingStructure,
    ChoosingSchemaTarget,
    ReadingSchemaNames,
    ComparingSchemas,
    ReviewingSchemaMigration,
    ApplyingSchemaMigration,
    ReadingDataTargets,
    ComparingData,
    ReviewingDataTransfer,
    ApplyingDataTransfer,
    Sql(SqlMode),
    SqlScript(sql_results::ScriptPhase),
    ReviewingSqlWrite,
    ApplyingSqlWrite,
    Exporting,
    InspectingImport,
    ReviewingImport,
    ApplyingImport,
    CheckingEditEligibility,
    ReviewingEdits,
    ApplyingEdits,
    ReconcilingEdits,
    Saving,
    Removing,
}

enum Notice {
    InvalidAddress,
    HostKeyTrustFailed,
    ConnectionTestPassed,
    InvalidSessionTimeZone,
    InvalidCertificate,
    InvalidClientIdentity,
    // An SSH password the driver cannot pass to OpenSSH: empty, longer than 1024 bytes, or more than one line.
    InvalidSshPassword,
    // The SSH servers kept asking questions, or refusing answers, past the bounded number of tries of one sign-in.
    SshTooManyQuestions,
    DatabaseAccessDenied,
    // The operating system refused the companion access to the chosen DuckDB file.
    DuckDbFileAccessDenied,
    InvalidProfile,
    ProfilesUnavailable,
    SavedConnectionBusy,
    KeychainUnavailable,
    ProfileSaved,
    PasswordUpdated,
    PasswordProfileChanged,
    TlsTrustUpdated,
    TlsTrustProfileChanged,
    ProfileTemplateImported,
    ProfileTemplateInvalid,
    ProfileNameExists,
    ProfileRemoved,
    ProfileSaveFailed,
    PendingEdits,
    SelectedRowsCannotBeDeleted,
    ProfileWriteChanged,
    AuditUnavailable,
    AuditDeliveryUnavailable,
    AuditUnreadable,
    MysqlEditTableUnsupported,
    SqlServerEditTableUnsupported,
    SqlServerEditPrivileges,
    SqlServerEditStale,
    EditReviewRejected,
    EditApplyRejected,
    EditApplied,
    EditAppliedReloadFailed,
    EditOutcomeUnknown,
    StructureIncomplete,
    SqlServerColumnComparisonIncomplete,
    StructureCopied,
    SchemaRefreshed,
    SchemaCompareProfileChanged,
    SchemaComparisonUnavailable,
    DataComparison(String),
    SchemaComparisonNeedsConnection,
    MigrationSqlCopied,
    DataTabLimit,
    Exported(String),
    ExportCancelled,
    QueryCancelled,
    NoRelatedRecord,
    BuildSelectRequiresVisibleSearchColumns,
    ExportDestinationExists,
    ExportSourceChanged,
    ExportFileFailed,
    RecoveryStatus { message: String, error: bool },
    RecoveryCertificateRequired(Engine),
    Imported(String),
    RowsCopied(String),
    ImportIssue(String),
    Failed(driver::ProbeError),
}

impl PostgresPreview {
    pub(super) fn connection_form_is_open(&self) -> bool {
        self.connection_form.is_some()
    }
    pub(super) fn notebook_owner(&self) -> Option<gpui::EntityId> {
        self.session.as_ref().map(workspace::Session::connection_id)
    }

    /// The notebook runs SQL cells; Redis and MongoDB connections read through their own consoles and have no SQL to
    /// run.
    pub(super) fn notebook_unavailable(&self) -> bool {
        self.session.as_ref().is_some_and(|session| session.endpoint.engine.has_console())
    }

    pub(super) fn notebook_query(
        &self,
        sql: String,
        cancellation: QueryCancellation,
        cx: &mut Context<DatabasePage>,
    ) -> Option<gpui::Task<Result<database::Preview, String>>> {
        let session = self.session.as_ref()?;
        let (endpoint, password, ca) = (session.endpoint.clone(), session.password.clone(), session.ca.clone());
        Some(cx.background_spawn(async move {
            let input = driver::SqlRead { sql: &sql, range: None, explain: false, values: None };
            match driver::sql_preview(endpoint, password, ca.as_deref(), input, &cancellation) {
                Ok(driver::SqlOutcome::Preview(preview)) => Ok(preview),
                Ok(driver::SqlOutcome::Parameters(_)) => Err(t("Run parameterized queries in a SQL tab.").into()),
                Err(error) => Err(Notice::Failed(error).label().to_owned()),
            }
        }))
    }

    pub(super) fn analysis_sources(&self) -> Option<(super::result_analysis::Snapshot, Vec<super::result_analysis::Snapshot>)> {
        self.session.as_ref()?.analysis_sources()
    }

    pub(super) fn schema_diagram_owner(&self) -> Option<gpui::EntityId> {
        self.session.as_ref().filter(|session| driver::supports_schema_snapshot(session.endpoint.engine)).map(workspace::Session::connection_id)
    }

    fn diagram_table(&self, schema: &str, name: &str) -> Option<&driver::RemoteRelation> {
        self.session.as_ref()?.catalog.relations.iter().find(|relation| relation.kind == "table" && relation.schema == schema && relation.name == name)
    }

    pub(super) fn has_diagram_table(&self, schema: &str, name: &str) -> bool {
        self.diagram_table(schema, name).is_some()
    }

    pub(super) fn schema_diagram_task(
        &self,
        cancellation: QueryCancellation,
        cx: &mut Context<DatabasePage>,
    ) -> Option<gpui::Task<Result<super::schema_diagram::SchemaGraph, String>>> {
        use super::schema_diagram::{DiagramTable, SchemaGraph};
        use super::schema_view::relationships::{Edge, Node};

        let session = self.session.as_ref().filter(|session| driver::supports_schema_snapshot(session.endpoint.engine))?;
        let endpoint = session.endpoint.clone();
        let password = session.password.clone();
        let ca = session.ca.clone();
        let schema = session
            .data
            .selected
            .as_ref()
            .map(|relation| relation.schema.clone())
            .or_else(|| session.catalog.relations.first().map(|relation| relation.schema.clone()))
            .unwrap_or_else(|| match endpoint.engine {
                // Unreachable for ClickHouse, DuckDB and Redis: `supports_schema_snapshot` refuses them above.
                Engine::Mysql | Engine::ClickHouse | Engine::Redis | Engine::MongoDb => endpoint.database.clone(),
                Engine::SqlServer => "dbo".into(),
                Engine::Postgres | Engine::Cockroach => "public".into(),
                Engine::DuckDb => endpoint::DUCKDB_DEFAULT_SCHEMA.into(),
            });
        Some(cx.background_spawn(async move {
            let snapshot =
                driver::schema_snapshot(endpoint, password, ca.as_deref(), &schema, &cancellation).map_err(|error| Notice::Failed(error).label().to_owned())?;
            let tables: Vec<_> = snapshot
                .tables
                .iter()
                .filter(|table| table.object.kind == "table")
                .map(|table| DiagramTable {
                    node: Node { schema: table.object.schema.clone(), name: table.object.name.clone() },
                    columns: table.columns.iter().map(|column| (column.name.clone(), column.data_type.clone(), column.primary_key > 0)).collect(),
                })
                .collect();
            let mut edges = Vec::new();
            for table in snapshot.tables {
                let from = Node { schema: table.object.schema, name: table.object.name };
                for key in table.foreign_keys {
                    let to = Node { schema: key.target_schema, name: key.target_name };
                    edges.push(Edge {
                        name: Some(key.name),
                        from: from.clone(),
                        target_visible: tables.iter().any(|table| table.node == to),
                        to,
                        columns: key.columns.into_iter().map(|column| (column.from, column.to)).collect(),
                        on_update: key.on_update,
                        on_delete: key.on_delete,
                    });
                }
            }
            Ok(SchemaGraph { scope: schema, tables, edges, limited: !snapshot.scope_complete || snapshot.relationships_limited })
        }))
    }

    pub(super) fn design_scope(&self) -> Option<(database::SqlDialect, Option<String>)> {
        let session = self.session.as_ref()?;
        let dialect = match session.endpoint.engine {
            Engine::Postgres => database::SqlDialect::Postgres,
            Engine::Mysql => database::SqlDialect::Mysql,
            Engine::SqlServer => database::SqlDialect::SqlServer,
            // Designs become DDL a workspace applies; CockroachDB, ClickHouse, DuckDB and Redis have no write path here.
            Engine::Cockroach | Engine::ClickHouse | Engine::DuckDb | Engine::Redis | Engine::MongoDb => return None,
        };
        let schema = session
            .data
            .selected
            .as_ref()
            .map(|relation| relation.schema.clone())
            .or_else(|| matches!(session.endpoint.engine, Engine::Mysql).then(|| session.endpoint.database.clone()));
        Some((dialect, schema))
    }

    fn clear_comparison_reports(&mut self) {
        self.schema_report = None;
        self.data_report = None;
    }

    fn comparison_open(&self) -> bool {
        self.schema_report.is_some() || self.data_report.is_some()
    }
    pub(super) fn saved_query_owner(&self) -> Option<SavedQueryOwner> {
        let session = self.session.as_ref()?;
        let document = if session.sql_active() { session.sql.tab_id } else { session.data.id };
        let scope_key = session
            .profile
            .as_ref()
            .map_or_else(|| endpoint_scope_key(&session.endpoint, session.ca.as_deref()), |profile| format!("profile/{}", profile.id()));
        Some(SavedQueryOwner::Remote { connection: session.connection_id(), document, scope_key })
    }

    pub(super) fn saved_query_sql(&self) -> Option<&Entity<TextField>> {
        let session = self.session.as_ref().filter(|session| session.sql_active())?;
        Some(&session.sql.field)
    }

    pub(super) fn can_open_saved_query(&self) -> bool {
        self.session.as_ref().is_some_and(workspace::Session::can_open_sql)
    }

    pub(super) fn picker_is_open(&self) -> bool {
        self.picker.is_some()
    }

    pub(super) fn active_picker(&self) -> Option<&Entity<Picker>> {
        self.picker.as_ref().map(|state| &state.picker)
    }

    pub(super) fn stop(&mut self, cx: &App) {
        self.connection_form = None;
        if !self.applying() {
            self.clear_comparison_reports();
        }
        if !self.applying() && self.import.as_ref().is_none_or(|flow| !flow.outcome_unknown()) {
            self.import = None;
        }
        // Retain drafts and unconfirmed outcomes if the module is disabled.
        if self.navigation_blocked() {
            if !self.applying() {
                self.picker = None;
                self.cancel_work();
            }
            return;
        }
        self.picker = None;
        self.notice = None;
        self.park_sql_drafts(cx);
        self.session = None;
        self.completion_load = None;
        self.completion_note = None;
        self.cancel_work();
    }

    fn cancel_work(&mut self) {
        if let Some(work) = self.work.take() {
            work.cancellation.cancel();
        }
    }

    fn start_work(&mut self, kind: WorkKind) -> (u64, QueryCancellation) {
        self.cancel_work();
        self.item_generation = self.item_generation.wrapping_add(1);
        let cancellation = QueryCancellation::default();
        self.work = Some(Work { id: self.item_generation, kind, cancellation: cancellation.clone() });
        self.notice = None;
        (self.item_generation, cancellation)
    }

    fn finish_work(&mut self, id: u64) -> bool {
        if self.work.as_ref().is_none_or(|work| work.id != id) {
            return false;
        }
        self.work.take();
        true
    }

    pub(super) fn running(&self) -> bool {
        self.work.is_some()
    }

    pub(super) fn can_cancel(&self) -> bool {
        self.work.as_ref().is_some_and(|work| {
            !work.cancellation.is_cancelled()
                && !matches!(
                    work.kind,
                    WorkKind::Saving
                        | WorkKind::SavingPassword
                        | WorkKind::SavingTlsTrust
                        | WorkKind::Removing
                        | WorkKind::RemovingTransferJobRecord
                        | WorkKind::ExportingAudit
                        | WorkKind::ApplyingEdits
                        | WorkKind::ApplyingImport
                        | WorkKind::ApplyingDataTransfer
                        | WorkKind::ReviewingSchemaMigration
                        | WorkKind::ApplyingSchemaMigration
                        | WorkKind::ApplyingSqlWrite
                        | WorkKind::ApplyingServerRestore
                        | WorkKind::UpdatingRecoveryService
                )
        })
    }

    pub(super) fn exporting(&self) -> bool {
        self.work.as_ref().is_some_and(|work| matches!(work.kind, WorkKind::Exporting | WorkKind::ExportingProfileTemplate))
    }

    fn applying(&self) -> bool {
        self.work.as_ref().is_some_and(|work| {
            matches!(
                work.kind,
                WorkKind::ApplyingEdits
                    | WorkKind::ApplyingImport
                    | WorkKind::ApplyingDataTransfer
                    | WorkKind::ApplyingSchemaMigration
                    | WorkKind::ApplyingSqlWrite
                    | WorkKind::ApplyingServerRestore
                    | WorkKind::SavingPassword
                    | WorkKind::SavingTlsTrust
            )
        })
    }

    pub(super) fn navigation_blocked(&self) -> bool {
        self.applying() || self.import.is_some() || self.session.as_ref().is_some_and(workspace::Session::has_pending_edits)
    }

    fn environment(&self) -> Environment {
        self.session.as_ref().and_then(|session| session.profile.as_ref()).map_or(Environment::default(), |profile| profile.environment)
    }

    fn effective_environment(&self) -> Environment {
        self.session.as_ref().map_or(Environment::Unclassified, |session| effective_environment(&self.policy, &session.endpoint, self.environment()))
    }

    pub(super) fn environment_indicator(&self, p: &Palette) -> (String, u32) {
        let environment = self.effective_environment();
        let label = if self.managed_environment() { tf("{} (managed)", &[&environment.label()]) } else { environment.label().to_owned() };
        let color = match environment {
            Environment::Unclassified => p.text_muted,
            Environment::Development => p.success,
            Environment::Staging => p.warning,
            Environment::Production => p.danger,
        };
        (label, color)
    }

    fn managed_environment(&self) -> bool {
        self.session.as_ref().is_some_and(|session| matches!(self.policy.classification(&session.endpoint), policy::Classification::Managed(_)))
    }

    pub(super) fn editing_armed(&self) -> bool {
        self.session.as_ref().is_some_and(|session| session.data_active() && session.data.edit.armed) && self.row_edits_available()
    }

    pub(super) fn running_sql(&self) -> bool {
        self.work.as_ref().is_some_and(|work| matches!(work.kind, WorkKind::Sql(_) | WorkKind::SqlScript(_)))
    }

    pub(super) fn sql_editor_visible(&self) -> bool {
        self.import.is_none() && !self.comparison_open() && self.session.as_ref().is_some_and(workspace::Session::sql_active)
    }

    pub(super) fn uses_workspace_catalog(&self) -> bool {
        self.import.is_none() && self.schema_report.is_none() && !self.data_report.as_ref().is_some_and(|report| report.is_paged())
    }

    pub(super) fn can_save(&self) -> bool {
        !self.running() && self.unsaved()
    }

    /// Whether the connection could be saved and is not: a DuckDB file is never saved (as a SQLite file is not), so it
    /// is never unsaved either.
    pub(super) fn unsaved(&self) -> bool {
        self.session.as_ref().is_some_and(|session| session.profile.is_none() && !session.endpoint.engine.is_local_file())
    }

    pub(super) fn connected(&self) -> bool {
        self.session.is_some()
    }

    pub(super) fn client_identity_active(&self) -> bool {
        self.session.as_ref().is_some_and(|session| session.endpoint.client_identity_required())
    }

    pub(super) fn connection_label(&self) -> Option<&str> {
        let session = self.session.as_ref()?;
        Some(session.profile.as_ref().map_or_else(|| session.endpoint.display_name(), |profile| &profile.name))
    }

    /// The file a DuckDB connection reads, shown beside its name as a SQLite file's is.
    pub(super) fn connection_path(&self) -> Option<&str> {
        self.session.as_ref()?.endpoint.path()
    }

    pub(super) fn reviewed_writes_available(&self) -> bool {
        self.session
            .as_ref()
            .filter(|session| session.endpoint.engine.supports_full_workspace() && !session.endpoint.client_identity_required())
            .and_then(|session| session.profile.as_ref())
            .is_some_and(|profile| self.policy.allows_for(&profile.endpoint, profile.environment))
    }

    fn row_edits_available(&self) -> bool {
        if let Some(session) = self.session.as_ref().filter(|session| session.endpoint.engine == Engine::SqlServer) {
            return session.profile.as_ref().is_some_and(|profile| {
                profile.endpoint == session.endpoint
                    && profile.ca == session.ca
                    && self.policy.allows_sqlserver_row_write(&profile.endpoint, profile.environment)
            });
        }
        self.reviewed_writes_available()
    }

    pub(super) fn write_access_label(&self) -> &'static str {
        if self.client_identity_active() {
            t("Read-only")
        } else if self
            .session
            .as_ref()
            .is_some_and(|session| matches!(session.endpoint.engine, Engine::Cockroach | Engine::ClickHouse | Engine::DuckDb | Engine::Redis | Engine::MongoDb))
        {
            // CockroachDB, ClickHouse, DuckDB and Redis connections only read: no policy or environment can enable writes.
            t("Read-only")
        } else if self.editing_armed() {
            t("Staged edits enabled")
        } else if self.session.as_ref().is_some_and(|session| session.endpoint.engine == Engine::SqlServer) {
            if self.row_edits_available() { t("Row edits require review") } else { t("Read-only") }
        } else if self.reviewed_writes_available() {
            t("Writes require review")
        } else if let Some(label) = self.managed_policy_block_label() {
            label
        } else if self.unsaved() {
            t("Read-only until saved")
        } else {
            t("Read-only")
        }
    }

    pub(super) fn managed_policy_block_label(&self) -> Option<&'static str> {
        let session = self.session.as_ref()?;
        let environment = self.environment();
        if self.policy.status() == policy::Status::Unavailable {
            return environment.allows_reviewed_writes().then(|| t("Managed database policy unavailable"));
        }
        match self.policy.classification(&session.endpoint) {
            policy::Classification::Managed(managed) if session.profile.is_some() && managed != environment => {
                Some(t("Profile environment differs from managed policy"))
            }
            policy::Classification::Unlisted => Some(t("Endpoint unlisted by managed policy")),
            policy::Classification::Conflict => Some(t("Managed endpoint policies disagree")),
            _ if environment.allows_reviewed_writes() && !self.row_edits_available() => Some(t("Writes blocked by managed policy")),
            _ => None,
        }
    }

    pub(super) fn ssh_label(&self) -> Option<String> {
        self.session.as_ref().and_then(|session| ssh::route_label(&session.endpoint))
    }

    pub(super) fn connection_security(&self) -> Option<(&'static str, String)> {
        let session = self.session.as_ref()?;
        // A DuckDB file is read on this computer: no network, TLS or route to describe.
        if session.endpoint.engine.is_local_file() {
            return Some((t("Local file"), t("Opened read-only").to_owned()));
        }
        let trust = if session.ca.is_some() { t("TLS · Custom CA") } else { t("TLS · System trust") };
        let mut route = if session.endpoint.client_identity_required() {
            t("Direct connection with client certificate").to_owned()
        } else {
            self.ssh_label().unwrap_or_else(|| t("Direct connection").to_owned())
        };
        if let Some(zone) = session.endpoint.mysql_session_time_zone() {
            route.push_str(&format!(" · UTC{zone}"));
        }
        Some((trust, route))
    }

    pub(super) fn engine_label(&self) -> Option<&'static str> {
        self.session.as_ref().map(|session| session.endpoint.engine.label())
    }
}

impl Drop for PostgresPreview {
    fn drop(&mut self) {
        if !self.applying() {
            self.cancel_work();
        }
    }
}

fn effective_environment(policy: &policy::Policy, endpoint: &Endpoint, local: Environment) -> Environment {
    match policy.classification(endpoint) {
        policy::Classification::Local => local,
        policy::Classification::Managed(environment) => environment,
        policy::Classification::Unlisted if policy.status() == policy::Status::Unavailable => local,
        policy::Classification::Unlisted | policy::Classification::Conflict => Environment::Unclassified,
    }
}

fn profile_write_error(error: &(dyn std::error::Error + 'static)) -> Notice {
    if error.downcast_ref::<policy::Denied>().is_some() {
        Notice::Failed(driver::ProbeError::PolicyDenied)
    } else if error.downcast_ref::<audit_delivery::Unavailable>().is_some() {
        Notice::AuditDeliveryUnavailable
    } else if error.downcast_ref::<audit::Unavailable>().is_some() {
        Notice::AuditUnavailable
    } else {
        Notice::ProfileWriteChanged
    }
}

impl DatabasePage {
    pub(super) fn watch_database_policy(&mut self, cx: &mut Context<Self>) {
        self.refresh_database_policy(cx);
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(std::time::Duration::from_secs(3)).await;
                if this.update(cx, |page, cx| page.refresh_database_policy(cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    fn refresh_database_policy(&mut self, cx: &mut Context<Self>) {
        if self.postgres.policy_loading || !cx.global::<Settings>().database_enabled {
            return;
        }
        self.postgres.policy_loading = true;
        let read = cx.background_spawn(async { policy::Policy::read() });
        cx.spawn(async move |page, cx| {
            let policy = read.await;
            page.update(cx, |page, cx| {
                page.postgres.policy_loading = false;
                if page.postgres.policy != policy {
                    page.postgres.policy = policy;
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    pub(super) fn open_postgres_probe(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.choosing_file
            || self.query_cancel.is_some()
            || self.postgres.running_sql()
            || self.sqlite_recovery_work.is_some()
            || self.sqlite_edit_navigation_blocked()
            || self.sqlite_import_blocks_navigation()
            || !cx.global::<Settings>().database_enabled
        {
            return;
        }
        if self.postgres.running() {
            if self.postgres.can_cancel() {
                if let Some(work) = self
                    .postgres
                    .work
                    .as_ref()
                    .filter(|work| matches!(work.kind, WorkKind::Exporting | WorkKind::ExportingProfileTemplate | WorkKind::BackingUpServer))
                {
                    work.cancellation.cancel();
                } else {
                    self.postgres.cancel_work();
                    self.postgres.notice = Some(Notice::Failed(driver::ProbeError::Cancelled));
                }
                cx.notify();
            }
            return;
        }
        if self.postgres.navigation_blocked() {
            self.postgres.notice = Some(Notice::PendingEdits);
            cx.notify();
            return;
        }
        if self.postgres.picker.is_some() {
            self.dismiss_postgres_picker(window, cx);
            return;
        }
        self.inline_picker = None;
        let (id, _) = self.postgres.start_work(WorkKind::Profiles);
        cx.spawn_in(window, async move |this, cx| {
            let result = saved::load_saved_connections(cx).await;
            this.update_in(cx, |page, window, cx| {
                if !page.postgres.finish_work(id) {
                    return;
                }
                match result {
                    Ok((store, saved)) => page.pick_postgres_profile(store, saved, window, cx),
                    Err(_) => {
                        page.prompt_database_engine(window, cx);
                        page.postgres.notice = Some(Notice::ProfilesUnavailable);
                    }
                }
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    pub(super) fn set_postgres_picker(
        &mut self,
        picker: Entity<Picker>,
        confirm: impl FnMut(&mut Self, &Entity<Picker>, Pick, &mut Window, &mut Context<Self>) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_postgres_picker_with_focus(picker, None, confirm, window, cx);
    }

    pub(super) fn set_postgres_picker_with_focus(
        &mut self,
        picker: Entity<Picker>,
        return_focus: Option<FocusHandle>,
        mut confirm: impl FnMut(&mut Self, &Entity<Picker>, Pick, &mut Window, &mut Context<Self>) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let subscription = cx.subscribe_in(&picker, window, move |page, picker, event: &PickerEvent, window, cx| {
            if page.postgres.picker.as_ref().is_none_or(|active| &active.picker != picker) {
                return;
            }
            match event {
                PickerEvent::Confirm(pick) => confirm(page, picker, *pick, window, cx),
                PickerEvent::Dismiss => {
                    page.dismiss_postgres_picker(window, cx);
                    if let Some(focus) = &return_focus {
                        window.focus(focus);
                    }
                }
                _ => {}
            }
        });
        window.focus(&picker.focus_handle(cx));
        self.postgres.picker = Some(browse::InlinePicker { picker, _subscription: subscription });
        cx.notify();
    }

    fn prompt_database_engine(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let engines =
            [Engine::Postgres, Engine::Mysql, Engine::SqlServer, Engine::Cockroach, Engine::ClickHouse, Engine::DuckDb, Engine::Redis, Engine::MongoDb];
        let mut items: Vec<_> = engines.iter().map(|engine| pick_item(engine.label(), None)).collect();
        let recovery = (!self.postgres.connected()).then_some(items.len());
        if recovery.is_some() {
            items.push(pick_item(t("SQLite backup and restore…"), None));
        }
        let jobs = items.len();
        items.push(pick_item(t("Recovery jobs…"), None));
        let transfers = items.len();
        items.push(pick_item(t("Transfer jobs…"), None));
        let picker = cx.new(|cx| {
            Picker::new(vec![Source::List { prefix: "", items }], t("Choose a database engine"), "", None, cx).with_action_menu([engines.len(), 0, 0, 0])
        });
        self.set_postgres_picker(
            picker,
            move |page, _, pick, window, cx| {
                if let Pick::Item { index, .. } = pick {
                    if let Some(&engine) = engines.get(index) {
                        page.open_database_connection_form(engine, window, cx);
                    } else if Some(index) == recovery {
                        page.open_sqlite_recovery(window, cx);
                    } else if index == jobs {
                        page.open_recovery_jobs(window, cx);
                    } else if index == transfers {
                        page.open_transfer_jobs(window, cx);
                    }
                }
            },
            window,
            cx,
        );
    }

    #[cfg(test)]
    fn prompt_postgres_address(&mut self, engine: Engine, window: &mut Window, cx: &mut Context<Self>) {
        if !driver::available() {
            self.dismiss_postgres_picker(window, cx);
            self.postgres.notice = Some(Notice::Failed(driver::ProbeError::Unavailable));
            cx.notify();
            return;
        }
        self.postgres.notice = None;
        let source = Source::Input { verb: t("Connection security"), kind: InputKind::Text };
        let picker = cx.new(|cx| {
            Picker::new(vec![source], &tf("{} address", &[&engine.label()]), "", None, cx)
                .with_message(tf("Use user@host:port database. The default port is {}.", &[&engine.port()]))
        });
        self.set_postgres_picker(
            picker,
            move |page, picker, _, window, cx| match Endpoint::parse_for(engine, picker.read(cx).query()) {
                Some(endpoint) => page.prompt_postgres_trust(endpoint, window, cx),
                None => {
                    page.postgres.notice = Some(Notice::InvalidAddress);
                    cx.notify();
                }
            },
            window,
            cx,
        );
    }

    fn choose_postgres_ca(&mut self, endpoint: Endpoint, window: &mut Window, cx: &mut Context<Self>) {
        self.dismiss_postgres_picker(window, cx);
        let (id, _) = self.postgres.start_work(WorkKind::Certificate);
        let selection = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(t("Choose a PEM CA certificate…").into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = match selection.await {
                Ok(Ok(Some(paths))) => {
                    if let Some(path) = paths.into_iter().next() {
                        let task = cx.background_spawn(async move { read_ca(&path) });
                        Some(task.await)
                    } else {
                        None
                    }
                }
                Ok(Err(_)) => Some(Err(std::io::Error::other("certificate selection failed"))),
                _ => None,
            };
            this.update_in(cx, |page, window, cx| {
                if !page.postgres.finish_work(id) {
                    return;
                }
                match result {
                    Some(Ok(ca)) => page.prompt_postgres_password(endpoint, Some(ca), None, window, cx),
                    Some(Err(_)) => {
                        page.prompt_postgres_trust(endpoint, window, cx);
                        page.postgres.notice = Some(Notice::InvalidCertificate);
                    }
                    None => page.prompt_postgres_trust(endpoint, window, cx),
                }
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn prompt_postgres_password(&mut self, endpoint: Endpoint, ca: Option<String>, profile: Option<Profile>, window: &mut Window, cx: &mut Context<Self>) {
        self.prompt_postgres_password_for_job(endpoint, ca, profile, None, window, cx);
    }

    fn prompt_postgres_password_for_job(
        &mut self,
        endpoint: Endpoint,
        ca: Option<String>,
        profile: Option<Profile>,
        job: Option<schema_compare::data::OpenTransferJob>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.postgres.notice = None;
        let source = Source::Secret { verb: t("Connect") };
        let picker =
            cx.new(|cx| Picker::new(vec![source], t("Database password"), "", None, cx).with_message(t("The password is kept in memory while connected.")));
        let mut connection = Some((endpoint, ca, profile, job));
        self.set_postgres_picker(
            picker,
            move |page, picker, _, window, cx| {
                if let Some((endpoint, ca, profile, job)) = connection.take() {
                    let password = picker.read(cx).query().to_owned();
                    picker.update(cx, |picker, cx| picker.set_query(String::new(), cx));
                    page.dismiss_postgres_picker(window, cx);
                    let target = ConnectionTarget { endpoint, ca, profile, lease: None };
                    page.connect_postgres_for_job(target, password, PasswordOrigin::Entered, job, window, cx);
                }
            },
            window,
            cx,
        );
    }

    pub(super) fn dismiss_postgres_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.postgres.picker = None;
        self.postgres.notice = None;
        window.focus(&self.toolbar_focus[ToolbarAction::ProbePostgres as usize]);
        cx.notify();
    }

    pub(super) fn open_remote_saved_query(&mut self, sql: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.postgres.session.as_mut() else { return };
        if session.open_sql(window, cx) {
            self.postgres.schema_report = None;
            self.postgres.data_report = None;
            session.reveal_document(session.sql.tab_id);
            session.sql.field.update(cx, |field, cx| field.set_text(sql, cx));
            window.focus(&session.sql.field.focus_handle(cx));
            cx.notify();
        }
    }

    #[cfg(test)]
    fn connect_postgres(
        &mut self,
        endpoint: Endpoint,
        ca: Option<String>,
        profile: Option<Profile>,
        password: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target = ConnectionTarget { endpoint, ca, profile, lease: None };
        self.connect_postgres_for_job(target, password, PasswordOrigin::Supplied, None, window, cx);
    }

    fn connect_postgres_for_job(
        &mut self,
        target: ConnectionTarget,
        password: String,
        origin: PasswordOrigin,
        job: Option<schema_compare::data::OpenTransferJob>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.postgres.navigation_blocked()
            || self.sqlite_edit_navigation_blocked()
            || self.sqlite_import_blocks_navigation()
            || !cx.global::<Settings>().database_enabled
        {
            return;
        }
        // Every password hop needs its password before the request is built; ask for the first missing one. The
        // catalog lease is a held transaction and is never kept across a prompt; connecting takes it again.
        if let Some(&hop) = target.endpoint.missing_ssh_passwords().first() {
            let target = ConnectionTarget { lease: None, ..target };
            self.prompt_ssh_password(target, password, origin, job, hop, None, window, cx);
            return;
        }
        // A route whose servers ask questions signs in first, answering them, into masters every run then goes
        // through; the connection goes on once they run. The catalog lease is not kept across the questions.
        if !target.endpoint.ssh_interactive_hops().is_empty() && target.endpoint.ssh_master().is_none() {
            let target = ConnectionTarget { lease: None, ..target };
            let endpoint = target.endpoint.clone();
            self.begin_ssh_sign_in(endpoint, ssh_master::AfterSignIn::Retry(ssh_host_keys::Retry::Connect { target, password, origin, job }), window, cx);
            return;
        }
        let ConnectionTarget { endpoint, ca, profile, lease } = target;
        let ad_hoc_sql_server = matches!(origin, PasswordOrigin::Entered) && endpoint.engine == Engine::SqlServer && profile.is_none() && job.is_none();
        // A local file has no password or TLS trust to ask for again, whatever the failure.
        let local_file = matches!(origin, PasswordOrigin::LocalFile) || endpoint.engine.is_local_file();
        let retry = (!local_file && !endpoint.client_identity_required() && (profile.is_some() || ad_hoc_sql_server))
            .then(|| (endpoint.clone(), ca.clone(), profile.clone()));
        // The same connection once more, after the user trusts an unknown SSH host key.
        let host_key_retry = (endpoint.clone(), ca.clone(), profile.clone(), password.clone());
        let (id, token) = self.postgres.start_work(WorkKind::Connecting);
        let task = cx.background_spawn(async move {
            let result = (|| {
                if job.as_ref().is_some_and(|job| !job.current()) {
                    return Err(schema_compare::data::transfer_job_changed_notice());
                }
                let mut lease = lease;
                if let Some(saved) = &profile {
                    if saved.endpoint != endpoint || saved.ca != ca {
                        return Err(saved_connection_lease_notice(profiles::ConnectionLeaseError::Changed, job.is_some()));
                    }
                    if let Some(transaction) = &lease {
                        transaction.require_current_connection(saved).map_err(|error| saved_connection_lease_notice(error, job.is_some()))?;
                    } else {
                        let store = profiles::Store::open_default().map_err(|_| Notice::ProfilesUnavailable)?;
                        lease = Some(store.lease_current_connection(saved).map_err(|error| saved_connection_lease_notice(error, job.is_some()))?);
                    }
                }
                driver::verify(endpoint.clone(), password.clone(), ca.as_deref(), &token).map_err(Notice::Failed)?;
                let catalog = driver::objects(endpoint.clone(), password.clone(), ca.as_deref(), &token).map_err(Notice::Failed)?;
                if let (Some(lease), Some(saved)) = (&lease, &profile) {
                    lease.require_current_connection(saved).map_err(|error| saved_connection_lease_notice(error, job.is_some()))?;
                }
                Ok((endpoint, ca, profile, password, catalog, lease))
            })();
            (result, job)
        });
        cx.spawn_in(window, async move |this, cx| {
            let (result, job) = task.await;
            this.update_in(cx, |page, window, cx| {
                if !page.postgres.finish_work(id) {
                    return;
                }
                match result {
                    Ok((endpoint, ca, profile, password, catalog, lease)) => {
                        page.postgres.approved_host_key = None;
                        if page.postgres.navigation_blocked() || !cx.global::<Settings>().database_enabled {
                            cx.notify();
                            return;
                        }
                        page.postgres.clear_comparison_reports();
                        page.postgres.connection_form = None;
                        page.saved_query_notice = None;
                        let entered_saved_password =
                            matches!(origin, PasswordOrigin::Entered) && profile.is_some() && job.is_none() && !endpoint.client_identity_required();
                        // A saved SSH password the server refused, replaced by one it just accepted, is saved again.
                        if let Some(saved) = profile.as_ref().filter(|_| endpoint.ssh_passwords().is_some()) {
                            let (saved, accepted) = (saved.clone(), endpoint.clone());
                            cx.spawn(async move |_, cx| {
                                if let Ok(store) = cx.background_spawn(async { profiles::Store::open_default() }).await {
                                    saved::update_saved_ssh_passwords(&store.credential_key(&saved), &accepted, cx).await;
                                }
                            })
                            .detach();
                        }
                        // Operations that address the saved profile (reviewed writes, password updates) reach the same
                        // hops, so its endpoint carries this connection's SSH passwords too; they are never saved.
                        let profile = profile.map(|mut saved| {
                            if let Some(passwords) = endpoint.ssh_passwords() {
                                saved.endpoint = saved.endpoint.clone().with_ssh_passwords(passwords.clone()).unwrap_or(saved.endpoint);
                            }
                            // And its SSH master: compare and transfer runs from this connection go through it.
                            if let Some(master) = endpoint.ssh_master() {
                                saved.endpoint = saved.endpoint.clone().with_ssh_master(master.clone()).unwrap_or(saved.endpoint);
                            }
                            saved
                        });
                        let mut session = workspace::Session::new(endpoint, ca, password, catalog, profile, window, cx);
                        session.entered_saved_password = entered_saved_password;
                        page.postgres.replace_sql_drafts(&mut session, window, cx);
                        window.focus(&session.focus_handle(cx));
                        page.sql_check = None;
                        page.postgres.session = Some(session);
                        drop(lease);
                        page.load_postgres_completion(cx);
                        if let Some(job) = job {
                            page.compare_saved_transfer_source(job, window, cx);
                        }
                    }
                    Err(notice) => {
                        if !local_file && page.postgres.offers_host_key(&notice) {
                            let (endpoint, ca, profile, password) = host_key_retry;
                            let target = ConnectionTarget { endpoint, ca, profile, lease: None };
                            page.prompt_host_key(notice, ssh_host_keys::Retry::Connect { target, password, origin, job }, window, cx);
                            cx.notify();
                            return;
                        }
                        if matches!(origin, PasswordOrigin::ConnectionForm) {
                            page.show_connection_form_error(notice, window);
                            cx.notify();
                            return;
                        }
                        // A refused SSH password is asked for again, for that hop only; the others keep theirs.
                        if let Notice::Failed(driver::ProbeError::Ssh(driver::SshIssue::AuthRejected { hop })) = notice
                            && !local_file
                        {
                            let (endpoint, ca, profile, password) = host_key_retry;
                            let endpoint = match endpoint.ssh_passwords().map(|passwords| passwords.without(hop)) {
                                Some(Some(rest)) => endpoint.without_ssh_passwords().with_ssh_passwords(rest),
                                _ => Some(endpoint.without_ssh_passwords()),
                            };
                            if let Some(endpoint) = endpoint {
                                let target = ConnectionTarget { endpoint, ca, profile, lease: None };
                                let refused = t("The SSH server did not accept the password. Check the SSH password and try again.");
                                page.prompt_ssh_password(target, password, origin, job, hop, Some(refused), window, cx);
                                cx.notify();
                                return;
                            }
                        }
                        if let Some((endpoint, ca, profile)) = retry
                            && (profile.is_some()
                                || (page.document_switch_allowed(cx)
                                    && !page.postgres.navigation_blocked()
                                    && !page.sqlite_edit_navigation_blocked()
                                    && !page.sqlite_import_blocks_navigation()))
                        {
                            match notice {
                                Notice::Failed(driver::ProbeError::ReadIssue(driver::ReadIssue::AuthenticationFailed)) => {
                                    page.prompt_postgres_password_for_job(endpoint, ca, profile, job, window, cx);
                                }
                                Notice::Failed(driver::ProbeError::ReadIssue(driver::ReadIssue::TlsFailed)) if profile.is_none() => {
                                    page.prompt_postgres_trust(endpoint, window, cx);
                                }
                                _ => {}
                            }
                        }
                        page.postgres.notice = Some(match notice {
                            // Refused while opening, before any statement ran: the file itself is out of reach.
                            Notice::Failed(driver::ProbeError::ReadIssue(driver::ReadIssue::DuckDbRefused)) if local_file => Notice::DuckDbFileAccessDenied,
                            Notice::Failed(driver::ProbeError::ReadIssue(driver::ReadIssue::PermissionDenied)) => Notice::DatabaseAccessDenied,
                            notice => notice,
                        });
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    pub(super) fn disconnect_postgres(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.postgres.navigation_blocked() {
            return;
        }
        self.postgres.stop(cx);
        self.sql_check = None;
        self.saved_query_notice = None;
        window.focus(&self.toolbar_focus[ToolbarAction::ProbePostgres as usize]);
        cx.notify();
    }

    pub(super) fn open_diagram_postgres_table(&mut self, schema: &str, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(relation) = self.postgres.diagram_table(schema, name).cloned() {
            self.open_postgres_relation(relation, window, cx);
            if let Some(focus) = self.postgres_focus(cx) {
                window.focus(&focus);
            }
        }
    }

    fn open_postgres_relation(&mut self, relation: driver::RemoteRelation, window: &mut Window, cx: &mut Context<Self>) {
        if self.postgres.session.as_ref().is_some_and(|session| session.catalog.relations.contains(&relation)) {
            self.open_visible_postgres_relation(relation, window, cx);
        }
    }

    fn open_visible_postgres_relation(&mut self, relation: driver::RemoteRelation, window: &mut Window, cx: &mut Context<Self>) {
        if !self.document_switch_allowed(cx) {
            return;
        }
        let Some(session) = self.postgres.session.as_mut() else { return };
        if !session.open_data(relation.clone(), cx) {
            self.postgres.notice = Some(Notice::DataTabLimit);
            cx.notify();
            return;
        }
        self.postgres.schema_report = None;
        self.postgres.data_report = None;
        session.show_data();
        if session.data.preview.is_some() || session.data.edit.has_pending() {
            cx.notify();
            return;
        }
        let owner = (session.connection_id(), session.data.id);
        let request = session.data.browse.request.clone();
        self.read_postgres_browse(owner, relation, request, window, cx);
    }

    fn active_postgres_browse(&self, identity: gpui::EntityId, tab_id: u64) -> Option<(&driver::BrowseRequest, &Preview)> {
        let session =
            self.postgres.session.as_ref().filter(|session| session.data_active() && session.connection_id() == identity && session.data.id == tab_id)?;
        Some((&session.data.browse.request, session.data.preview.as_ref()?))
    }

    fn request_postgres_browse(&mut self, identity: gpui::EntityId, tab_id: u64, request: driver::BrowseRequest, window: &mut Window, cx: &mut Context<Self>) {
        if !self.document_switch_allowed(cx) || self.active_postgres_browse(identity, tab_id).is_none() {
            return;
        }
        let Some(session) = self.postgres.session.as_ref().filter(|session| !session.data.edit.has_pending()) else { return };
        let Some(relation) = session.data.selected.clone() else { return };
        self.read_postgres_browse((identity, tab_id), relation, request, window, cx);
    }

    fn read_postgres_browse(
        &mut self,
        owner: (gpui::EntityId, u64),
        relation: driver::RemoteRelation,
        request: driver::BrowseRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.postgres.session.as_ref() else { return };
        let (endpoint, ca, password) = (session.endpoint.clone(), session.ca.clone(), session.password.clone());
        let (id, token) = self.postgres.start_work(WorkKind::Reading);
        let task = cx.background_spawn(async move {
            let result = driver::browse_object_ordered(endpoint, password, ca.as_deref(), &relation, &request, &token);
            (relation, request, result)
        });
        cx.spawn_in(window, async move |this, cx| {
            let (relation, request, result) = task.await;
            this.update_in(cx, |page, _, cx| {
                if !page.postgres.finish_work(id) {
                    return;
                }
                match result {
                    Ok((preview, time_order)) => {
                        if let Some(session) = page
                            .postgres
                            .session
                            .as_mut()
                            .filter(|session| (session.connection_id(), session.data.id) == owner && session.data.selected.as_ref() == Some(&relation))
                        {
                            session.set_preview(preview);
                            session.data.browse.request = driver::BrowseRequest { time_order, ..request };
                        }
                    }
                    Err(error) => page.postgres.notice = Some(Notice::Failed(error)),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn load_postgres_completion(&mut self, cx: &mut Context<Self>) {
        let Some(session) = &mut self.postgres.session else { return };
        let sql_server = session.endpoint.engine == Engine::SqlServer;
        let identity = session.connection_id();
        let revision = session.schema_revision;
        // SQL Server's browser also lists relations outside the editor's SELECT scope.
        let tables = session
            .catalog
            .relations
            .iter()
            .filter(|_| !sql_server)
            .map(|relation| PostgresCompletionRelation {
                schema: relation.schema.clone(),
                name: relation.name.clone(),
                columns: Vec::new(),
                unqualified_visible: false,
            })
            .collect::<Vec<_>>();
        let relation_matcher = Arc::new(completion_matcher(&session.endpoint, &tables, false));
        session.set_completion(relation_matcher, cx);
        // Redis's and MongoDB's consoles complete names the app already holds: there is no SQL catalog to ask the
        // companion for, and it refuses `sql-catalog` for both.
        if session.endpoint.engine.has_console() {
            self.postgres.completion_note = None;
            self.postgres.completion_load = None;
            return;
        }
        let sql_server_objects = sql_server.then(|| session.catalog.relations.clone());
        let (endpoint, ca, password) = (session.endpoint.clone(), session.ca.clone(), session.password.clone());
        self.postgres.completion_note = None;
        let cancellation = QueryCancellation::default();
        let token = cancellation.clone();
        let task = cx.background_spawn(async move {
            let mut catalog = driver::sql_catalog(endpoint.clone(), password, ca.as_deref(), None, &token)?;
            if let Some(objects) = sql_server_objects {
                catalog.truncated |= schema_refresh::retain_sqlserver_completion_tables(&objects, &mut catalog.tables);
            }
            let matcher = Arc::new(completion_matcher(&endpoint, &catalog.tables, catalog.timescale));
            Ok((matcher, catalog.truncated))
        });
        let completion = cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |page, cx| {
                let Some(session) = page.postgres.session.as_mut().filter(|session| session.connection_id() == identity && session.schema_revision == revision)
                else {
                    return;
                };
                match result {
                    Ok((matcher, truncated)) => {
                        session.set_completion(matcher, cx);
                        page.postgres.completion_note = truncated.then_some(CompletionNote::Partial);
                    }
                    Err(driver::ProbeError::Cancelled) => return,
                    Err(_) => page.postgres.completion_note = Some(CompletionNote::Unavailable),
                }
                cx.notify();
            })
            .ok();
        });
        self.postgres.completion_load = Some(CompletionLoad { _task: completion, cancellation });
    }

    pub(super) fn cancel_postgres_query(&mut self, cx: &mut Context<Self>) {
        if let Some(work) =
            self.postgres.work.as_ref().filter(|work| matches!(work.kind, WorkKind::Sql(_) | WorkKind::SqlScript(_)) && !work.cancellation.is_cancelled())
        {
            work.cancellation.cancel();
            cx.notify();
        }
    }

    pub(super) fn render_postgres_workspace(&self, compact: bool, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        self.postgres_workspace(compact, p, cx)
    }

    pub(super) fn postgres_focus(&self, cx: &App) -> Option<FocusHandle> {
        if let Some(report) = self.postgres.session.as_ref().and_then(|session| session.activity.as_ref()) {
            return Some(report.close.clone());
        }
        if let Some(report) = &self.postgres.data_report {
            return Some(report.focus_handle());
        }
        if let Some(report) = &self.postgres.schema_report {
            return Some(report.focus_handle());
        }
        self.postgres.session.as_ref().map(|session| session.focus_handle(cx))
    }
}

pub(super) fn pick_item(label: &str, detail: Option<String>) -> PickItem {
    PickItem { label: label.to_owned().into(), detail: detail.map(Into::into), keys: None }
}

fn completion_matcher(endpoint: &Endpoint, tables: &[PostgresCompletionRelation], timescale: bool) -> PostgresCompletion {
    match endpoint.engine {
        Engine::Postgres => PostgresCompletion::new(tables, timescale),
        Engine::Mysql => PostgresCompletion::for_mysql(&endpoint.database, tables),
        Engine::SqlServer => PostgresCompletion::for_sql_server(tables),
        // CockroachDB reads PostgreSQL SQL; it has no TimescaleDB.
        Engine::Cockroach => PostgresCompletion::new(tables, false),
        // ClickHouse resolves unqualified names in the profile's database, as MySQL does, and quotes names with
        // backticks; MySQL's completion is the closest.
        Engine::ClickHouse => PostgresCompletion::for_mysql(&endpoint.database, tables),
        // DuckDB's SQL and quoting follow PostgreSQL's, and the companion marks the relations of `main`, where DuckDB
        // resolves unqualified names, as `unqualified_visible`.
        Engine::DuckDb => PostgresCompletion::new(tables, false),
        // Redis has no SQL or relations to complete: its console offers the allowlisted command names
        // (`load_postgres_completion` never asks the companion for a catalog for it).
        Engine::Redis => PostgresCompletion::for_redis(&driver::redis::COMMANDS),
        // MongoDB's console completes its methods, command names, stages and operators, which the app holds.
        Engine::MongoDb => PostgresCompletion::for_mongodb(driver::mongodb::completion_names()),
    }
}

#[path = "workbench_database_postgres_pem.rs"]
mod pem;
use pem::{read_ca, read_pem_file};

/// The saved-query scope of a connection without a saved profile: its address (or its parts when the address does
/// not say it all), DuckDB file, trusted CA, SSH route with its jump hosts, client identity and MySQL session time
/// zone.
fn endpoint_scope_key(endpoint: &Endpoint, ca: Option<&str>) -> String {
    let mut digest = ring::digest::Context::new(&ring::digest::SHA256);
    digest.update(endpoint.engine.label().as_bytes());
    digest.update(b"\0");
    let plain = endpoint.clone().with_ssh_bastion(None).and_then(|endpoint| endpoint.with_mysql_session_time_zone(None));
    if Endpoint::parse_for(endpoint.engine, &endpoint.address()) == plain {
        digest.update(endpoint.address().as_bytes());
    } else {
        digest.update(b"structured\0");
        for value in [&endpoint.user, &endpoint.host, &endpoint.database] {
            digest.update(value.as_bytes());
            digest.update(b"\0");
        }
        digest.update(&endpoint.port.to_be_bytes());
    }
    // Only a DuckDB endpoint has a file, which is what tells two of them apart; a path holds no NUL.
    if let Some(path) = endpoint.path() {
        digest.update(b"\0duckdb-file\0");
        digest.update(path.as_bytes());
    }
    digest.update(b"\0");
    digest.update(ca.unwrap_or_default().as_bytes());
    if let Some(alias) = endpoint.ssh_bastion() {
        digest.update(b"\0ssh\0");
        digest.update(alias.as_bytes());
    }
    // Only with jump hosts, so a route without them keeps its scope; an alias holds no NUL.
    if !endpoint.ssh_jumps().is_empty() {
        digest.update(b"\0ssh-jumps");
        for jump in endpoint.ssh_jumps() {
            digest.update(b"\0");
            digest.update(jump.as_bytes());
        }
    }
    if let Some(identity) = endpoint.client_identity_digest.as_deref() {
        digest.update(b"\0client-identity\0");
        digest.update(identity.as_bytes());
    }
    if let Some(zone) = endpoint.mysql_session_time_zone() {
        digest.update(b"\0mysql-session-time-zone\0");
        digest.update(zone.as_bytes());
    }
    let fingerprint: String = digest.finish().as_ref().iter().map(|byte| format!("{byte:02x}")).collect();
    format!("endpoint/{fingerprint}")
}

#[cfg(test)]
#[path = "workbench_database_postgres_tests.rs"]
mod tests;
