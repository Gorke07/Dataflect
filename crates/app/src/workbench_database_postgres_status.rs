//! Status messages and notices for remote database work.

use super::*;

impl Notice {
    pub(super) fn label(&self) -> &str {
        match self {
            Self::InvalidAddress => t("Enter a database address in the form user@host:port database."),
            Self::HostKeyTrustFailed => t("Could not save the trusted SSH host key. Nothing was trusted."),
            Self::ConnectionTestPassed => t("Connection test passed."),
            Self::InvalidSessionTimeZone => t("Enter a UTC offset from -13:59 to +14:00, such as +00:00."),
            Self::InvalidCertificate => t("Choose a PEM certificate file no larger than 32 KiB."),
            Self::InvalidSshPassword => t("Enter an SSH password of up to 1024 bytes on a single line."),
            Self::SshTooManyQuestions => t("The SSH sign-in did not finish after several questions. Check the answers and connect again."),
            Self::InvalidClientIdentity => t("Choose a PEM client certificate and an unencrypted PEM private key."),
            Self::DatabaseAccessDenied => t("The database account does not have permission to open this database."),
            Self::DuckDbFileAccessDenied => t("Dataflect is not allowed to read this DuckDB file. Check its permissions, or choose another file."),
            Self::InvalidProfile => t("Enter a valid connection name."),
            Self::ProfilesUnavailable => t("Saved database connections could not be read."),
            Self::SavedConnectionBusy => t("Saved database connections are busy. Try again in a moment."),
            Self::KeychainUnavailable => t("The system credential store could not complete the operation."),
            Self::ProfileTemplateImported => t("Connection template imported."),
            Self::ProfileTemplateInvalid => t("Choose a valid Dataflect connection template of 32 KiB or smaller."),
            Self::ProfileNameExists => t("A saved connection already uses this name."),
            Self::ProfileSaved => t("Database connection saved."),
            Self::PasswordUpdated => t("The saved database password was updated."),
            Self::PasswordProfileChanged => t("This saved connection changed. Reconnect and try again."),
            Self::TlsTrustUpdated => t("Saved TLS trust updated."),
            Self::TlsTrustProfileChanged => t("The saved connection changed. Choose it again to update TLS trust."),
            Self::ProfileRemoved => t("Database connection removed."),
            Self::ProfileSaveFailed => t("The database connection could not be saved. Check the name and available storage."),
            Self::SelectedRowsCannotBeDeleted => t("Some selected rows cannot be staged for deletion."),
            Self::PendingEdits => t("Apply or discard the staged edits before changing connections."),
            Self::AuditUnavailable => t("Database audit history is unavailable. No write was started."),
            Self::AuditDeliveryUnavailable => t("Central database audit delivery could not be confirmed. No write was started."),
            Self::AuditUnreadable => t("Database audit history could not be read."),
            Self::ProfileWriteChanged => t("The saved connection could not be verified. Check the profile before editing."),
            Self::MysqlEditTableUnsupported => t("Row editing requires an InnoDB table without triggers and a direct TRIGGER grant on the table or database."),
            Self::SqlServerEditTableUnsupported => t("This SQL Server table does not meet the requirements for reviewed row editing."),
            Self::SqlServerEditPrivileges => t("The SQL Server account lacks the permissions required to review this cell."),
            Self::SqlServerEditStale => t("The SQL Server row or table changed. Discard the staged edit and reload the table."),
            Self::EditReviewRejected => t("The database could not prepare these edits. Check the primary key, column values, and permissions."),
            Self::EditApplyRejected => t("The database rejected the reviewed edits. Discard the draft and refresh the table to inspect its current values."),
            Self::EditApplied => t("Reviewed edits applied."),
            Self::EditAppliedReloadFailed => t("Reviewed edits applied. Reload the table to see the new values."),
            Self::EditOutcomeUnknown => t("The database did not confirm the commit. Reload the table and verify the affected rows before editing again."),
            Self::StructureIncomplete => t("The structure comparison requires complete metadata for both relations."),
            Self::SqlServerColumnComparisonIncomplete => t("Column comparison requires complete column metadata for both tables."),
            Self::StructureCopied => t("Copied to clipboard."),
            Self::SchemaRefreshed => t("Schema refreshed."),
            Self::SchemaCompareProfileChanged => t("A saved connection changed. Select the comparison again."),
            Self::SchemaComparisonUnavailable => t("Could not compare the selected schemas."),
            Self::DataComparison(message) => message,
            Self::SchemaComparisonNeedsConnection => t("Save another connection for this database engine to compare schemas."),
            Self::MigrationSqlCopied => t("Copied migration SQL to clipboard."),
            Self::DataTabLimit => t("Close a data tab before opening another table or view."),
            Self::Exported(message) => message,
            Self::ExportCancelled => t("Export cancelled."),
            Self::QueryCancelled => t("Query cancelled."),
            Self::NoRelatedRecord => t("No reachable foreign-key records for this row."),
            Self::BuildSelectRequiresVisibleSearchColumns => t("Clear the row search to build a SELECT for this wide relation."),
            Self::ExportSourceChanged => t("The export source changed. Choose the result again."),
            Self::ExportDestinationExists => t("The export file already exists. Choose a new filename."),
            Self::ExportFileFailed => t("Could not save the export. Check the destination and available space."),
            Self::RecoveryStatus { message, .. } => message,
            Self::RecoveryCertificateRequired(Engine::Postgres) => t("Add a CA certificate to use PostgreSQL backup and restore on Windows."),
            Self::RecoveryCertificateRequired(Engine::Mysql) => t("Add a CA certificate to use MySQL or MariaDB backup and restore."),
            Self::RecoveryCertificateRequired(
                Engine::SqlServer | Engine::Cockroach | Engine::ClickHouse | Engine::DuckDb | Engine::Redis | Engine::MongoDb,
            ) => t("Read-only"),
            Self::Imported(message) | Self::ImportIssue(message) | Self::RowsCopied(message) => message,
            Self::Failed(error) => match error {
                driver::ProbeError::Unavailable => t("The database driver is missing from this Dataflect build."),
                driver::ProbeError::IncompatibleDriver => t("The database driver is incompatible. Update or reinstall the complete Dataflect package."),
                driver::ProbeError::Cancelled => t("Database operation cancelled."),
                driver::ProbeError::TimedOut => t("Database operation timed out."),
                driver::ProbeError::PolicyDenied => t("Managed database policy blocks writes for this environment."),
                driver::ProbeError::BackupToolsUnavailable => t("Install the database client tools to create a backup."),
                driver::ProbeError::PostgresBackupCertificateRequired => t("Add a CA certificate to use PostgreSQL backup and restore on Windows."),
                driver::ProbeError::BackupTooLarge => t("The backup exceeds the supported size or verification limit."),
                driver::ProbeError::BackupSetupFailed => t("Could not prepare the backup connection."),
                driver::ProbeError::BackupVerificationFailed => t("The backup did not pass database verification."),
                driver::ProbeError::BackupUnsupported => t("Some database objects are outside the supported backup scope."),
                driver::ProbeError::Rejected => t("The server rejected the request. Check the connection and database permissions."),
                driver::ProbeError::ReadIssue(issue) => issue.label(),
                driver::ProbeError::OutputFailed => t("Could not save the export. Check the destination and available space."),
                driver::ProbeError::ExportTimeZoneRequired => t("Use a fixed session time zone, such as +00:00, to export MySQL or MariaDB TIMESTAMP columns."),
                driver::ProbeError::Ssh(issue) => match issue {
                    driver::SshIssue::InvalidAlias => {
                        t("Enter an SSH alias beginning with a letter or digit. Use letters, digits, dots, hyphens or underscores.")
                    }
                    driver::SshIssue::TlsRequired => t("A database connection through SSH requires verified database TLS."),
                    driver::SshIssue::ClientUnavailable => t("Install the system OpenSSH client to connect through a bastion."),
                    driver::SshIssue::ConnectionFailed => {
                        t("Could not open the SSH connection. Check the bastion address, trusted host key and authentication.")
                    }
                    driver::SshIssue::AuthRejected { .. } => t("The SSH server did not accept the password. Check the SSH password and try again."),
                    driver::SshIssue::InteractiveRequired { .. } => {
                        t("The SSH server asked a question, such as a one-time code. Choose One-time code for that host in the connection's SSH sign-in.")
                    }
                    driver::SshIssue::MasterUnavailable => t("The SSH sign-in that answered the server's questions has ended. Sign in again to continue."),
                },
                driver::ProbeError::SshHostKey(issue) => issue.label(),
                driver::ProbeError::InvalidResponse | driver::ProbeError::DriverFailed => t("The database driver could not complete the request."),
            },
        }
    }

    pub(super) fn is_error(&self) -> bool {
        !matches!(
            self,
            Self::ProfileSaved
                | Self::ConnectionTestPassed
                | Self::PasswordUpdated
                | Self::TlsTrustUpdated
                | Self::ProfileTemplateImported
                | Self::ProfileRemoved
                | Self::EditApplied
                | Self::StructureCopied
                | Self::SchemaRefreshed
                | Self::MigrationSqlCopied
                | Self::Exported(_)
                | Self::ExportCancelled
                | Self::QueryCancelled
                | Self::NoRelatedRecord
                | Self::RecoveryStatus { error: false, .. }
                | Self::Imported(_)
                | Self::RowsCopied(_)
                | Self::Failed(driver::ProbeError::Cancelled)
        )
    }
}

impl PostgresPreview {
    /// Say what a copy command put on the clipboard, or why it copied nothing.
    pub(in super::super) fn show_rows_copied(&mut self, message: String) {
        self.notice = Some(Notice::RowsCopied(message));
    }

    pub(in super::super) fn panel(&self, p: &Palette) -> impl IntoElement {
        let message = if let Some(work) = &self.work {
            (!matches!(work.kind, WorkKind::Profiles)).then(|| {
                (
                    match work.kind {
                        WorkKind::Profiles => t("Reading saved connections…"),
                        WorkKind::TestingConnection => t("Testing database connection…"),
                        WorkKind::SigningInSsh => t("Signing in to SSH…"),
                        WorkKind::Certificate => t("Choosing a CA certificate…"),
                        WorkKind::ClientIdentityFiles => t("Reading TLS client identity…"),
                        WorkKind::SshHosts => t("Reading SSH hosts…"),
                        WorkKind::ReadingProfileTemplate => t("Reading connection template…"),
                        WorkKind::ReadingAudit => t("Reading database audit history…"),
                        WorkKind::ExportingAudit => t("Exporting database audit history…"),
                        WorkKind::RecoveryJobs => t("Reading recovery jobs…"),
                        WorkKind::ReadingDatabaseJobs => t("Reading database jobs…"),
                        WorkKind::ReadingTransferJobs => t("Reading transfer jobs…"),
                        WorkKind::RemovingTransferJobRecord => t("Removing transfer record…"),
                        WorkKind::UpdatingRecoveryService => t("Updating background scheduling…"),
                        WorkKind::CheckingRecoveryTools => t("Checking database recovery tools…"),
                        WorkKind::BackingUpServer if work.cancellation.is_cancelled() => t("Cancelling backup…"),
                        WorkKind::BackingUpServer => t("Creating and verifying database backup…"),
                        WorkKind::ReviewingServerRestore => t("Verifying backup and destination…"),
                        WorkKind::ApplyingServerRestore => t("Creating and restoring database…"),
                        WorkKind::ExportingProfileTemplate if work.cancellation.is_cancelled() => t("Cancelling export…"),
                        WorkKind::ExportingProfileTemplate => t("Exporting connection template…"),
                        WorkKind::Credentials => t("Reading the system credential store…"),
                        WorkKind::Connecting => t("Connecting to the database…"),
                        WorkKind::VerifyingPassword => t("Verifying the new password…"),
                        WorkKind::VerifyingTlsTrust => t("Verifying TLS trust…"),
                        WorkKind::Reading => t("Reading database rows…"),
                        WorkKind::RefreshingSchema => t("Refreshing schema…"),
                        WorkKind::ReadingSessionActivity => t("Reading session activity…"),
                        WorkKind::ReadingStructure => t("Reading database structure…"),
                        WorkKind::ComparingStructure => t("Comparing database structures…"),
                        WorkKind::ChoosingSchemaTarget => t("Reading saved comparison connections…"),
                        WorkKind::ReadingSchemaNames => t("Reading source and target schemas…"),
                        WorkKind::ComparingSchemas => t("Comparing schemas…"),
                        WorkKind::ReviewingSchemaMigration => t("Verifying schema changes…"),
                        WorkKind::ApplyingSchemaMigration => t("Applying schema changes…"),
                        WorkKind::ReadingDataTargets => t("Reading target tables…"),
                        WorkKind::ComparingData => t("Comparing table data…"),
                        WorkKind::ReviewingDataTransfer => t("Preparing row transfer SQL…"),
                        WorkKind::ApplyingDataTransfer => t("Transferring selected rows…"),
                        WorkKind::Sql(_) | WorkKind::SqlScript(_) if work.cancellation.is_cancelled() => t("Cancelling query…"),
                        WorkKind::Sql(SqlMode::Run) => t("Running query…"),
                        WorkKind::Sql(SqlMode::Explain) => t("Reading query plan…"),
                        WorkKind::SqlScript(phase) => phase.label(),
                        WorkKind::ReviewingSqlWrite => t("Checking SQL write…"),
                        WorkKind::ApplyingSqlWrite => t("Applying reviewed SQL…"),
                        WorkKind::Exporting if work.cancellation.is_cancelled() => t("Cancelling export…"),
                        WorkKind::Exporting => t("Exporting data…"),
                        WorkKind::InspectingImport => t("Reading import file and destination columns…"),
                        WorkKind::ReviewingImport => t("Validating import rows…"),
                        WorkKind::ApplyingImport => t("Importing rows…"),
                        WorkKind::CheckingEditEligibility => t("Checking table editing requirements…"),
                        WorkKind::ReviewingEdits => t("Preparing change review…"),
                        WorkKind::ApplyingEdits => t("Applying reviewed edits…"),
                        WorkKind::ReconcilingEdits => t("Reloading table data…"),
                        WorkKind::Saving | WorkKind::SavingPassword | WorkKind::SavingTlsTrust => t("Saving database connection…"),
                        WorkKind::Removing => t("Removing database connection…"),
                    },
                    false,
                )
            })
        } else {
            self.notice.as_ref().map(|notice| (notice.label(), notice.is_error())).or_else(|| {
                if !self.session.as_ref().is_some_and(workspace::Session::sql_active) {
                    return None;
                }
                self.completion_note.as_ref().map(|note| {
                    (
                        match note {
                            CompletionNote::Partial => t("SQL completion is using a partial catalog."),
                            CompletionNote::Unavailable => t("Column suggestions are unavailable. Table suggestions are still available."),
                        },
                        false,
                    )
                })
            })
        };
        div().flex_none().min_w_0().when_some(message, |panel, (label, error)| {
            let label = label.to_owned();
            panel.child(
                div()
                    .debug_selector(|| "postgres-probe-status".into())
                    .relative()
                    .px(px(10.))
                    .py(px(6.))
                    .border_b_1()
                    .border_color(c(p.border))
                    .text_color(c(if error { p.danger } else { p.text_muted }))
                    .child(control(Control::live_status(t("Database Manager"), "postgres-probe-status", label.clone())))
                    .child(label),
            )
        })
    }
}
