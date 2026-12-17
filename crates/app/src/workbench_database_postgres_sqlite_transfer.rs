//! Capture one table from a chosen SQLite file for the reviewed PostgreSQL import.

use database::{RelationKind, SqliteFileIdentity};

use super::*;

impl DatabasePage {
    pub(super) fn list_transfer_tables(&mut self, target: Target, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_start_sqlite_transfer(cx) || !self.postgres.session.as_ref().is_some_and(|session| target.matches(session)) {
            return;
        }
        let (work, token) = self.postgres.start_work(WorkKind::InspectingImport);
        let task = cx.background_spawn(async move {
            let identity = SqliteFileIdentity::read(&path).map_err(|_| source_changed())?;
            let relations = database::sqlite_relations(&path).map_err(source_error)?;
            let tables: Vec<_> = relations.into_iter().filter(|relation| relation.kind == RelationKind::Table).map(|relation| relation.name).collect();
            if token.is_cancelled() {
                return Err(Notice::Failed(driver::ProbeError::Cancelled));
            }
            if tables.is_empty() {
                return Err(Notice::ImportIssue(t("The SQLite database contains no source tables.").to_owned()));
            }
            Ok((path, identity, tables))
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |page, window, cx| {
                if !page.postgres.finish_work(work) || !page.can_start_sqlite_transfer(cx) || !page.postgres.session.as_ref().is_some_and(|s| target.matches(s))
                {
                    return;
                }
                match result {
                    Ok((path, identity, tables)) => {
                        let items = tables.iter().map(|table| pick_item(&display_text(table), None)).collect();
                        let message = format!("{} → {} · {}", display_text(&file_label(&path)), display_text(&target.profile.name), target.relation_label());
                        let picker = cx.new(|cx| {
                            Picker::new(vec![Source::List { prefix: "", items }], t("Choose a source SQLite table"), "", None, cx).with_message(message)
                        });
                        let focus = page.toolbar_focus[ToolbarAction::ExportRemote as usize].clone();
                        page.set_postgres_picker_with_focus(
                            picker,
                            Some(focus),
                            move |page, _, pick, window, cx| {
                                let Pick::Item { source: 0, index } = pick else { return };
                                let Some(table) = tables.get(index).cloned() else { return };
                                page.dismiss_postgres_picker(window, cx);
                                if !page.can_start_sqlite_transfer(cx) {
                                    return;
                                }
                                let path = path.clone();
                                let identity = identity.clone();
                                page.inspect_import_source(target.clone(), move |token| capture_table(&path, &identity, &table, token), window, cx);
                            },
                            window,
                            cx,
                        );
                    }
                    Err(error) => page.postgres.notice = Some(error),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }
}

fn capture_table(
    path: &Path,
    identity: &SqliteFileIdentity,
    table: &str,
    token: &QueryCancellation,
) -> Result<(SourceFile, Option<BTreeMap<String, String>>), Notice> {
    let current = || SqliteFileIdentity::read(path).ok().as_ref() == Some(identity);
    if !current() {
        return Err(source_changed());
    }
    let snapshot = database::sqlite_postgres_snapshot(path, table, token).map_err(source_error)?;
    if !current() {
        return Err(source_changed());
    }
    let label = format!("{} · {}", file_label(path), display_text(table));
    let file = SourceFile::from_sqlite_snapshot(label, &snapshot).map_err(Notice::Failed)?;
    let types = snapshot.columns.into_iter().map(|column| (column.name, column.declared_type)).collect();
    Ok((file, Some(types)))
}

fn source_changed() -> Notice {
    Notice::ImportIssue(t("The source SQLite file is unavailable or has changed. Choose the file again.").to_owned())
}

fn source_error(error: database::Error) -> Notice {
    match error {
        database::Error::Cancelled => Notice::Failed(driver::ProbeError::Cancelled),
        database::Error::InvalidTransfer(issue) => Notice::ImportIssue(match issue {
            database::SqliteTransferIssue::InvalidTableName => t("Choose a valid SQLite table name for transfer.").into(),
            database::SqliteTransferIssue::TimedOut => t("The SQLite transfer snapshot exceeded its 90-second time limit.").into(),
            database::SqliteTransferIssue::PayloadTooLarge => t("The SQLite transfer snapshot exceeds the 16 MiB limit.").into(),
            database::SqliteTransferIssue::InvalidEncoding => t("The SQLite transfer snapshot contains invalid UTF-8.").into(),
            database::SqliteTransferIssue::TooManyColumns => t("The SQLite transfer exceeds 512 columns.").into(),
            database::SqliteTransferIssue::SchemaChanged => t("SQLite transfer columns do not match the table schema.").into(),
            database::SqliteTransferIssue::TooManyRows => t("The SQLite transfer exceeds 10,000 rows.").into(),
            database::SqliteTransferIssue::EmptyTable => t("The selected SQLite table has no rows to transfer.").into(),
            database::SqliteTransferIssue::UnsupportedTable => t("Choose an ordinary SQLite table for PostgreSQL transfer.").into(),

            database::SqliteTransferIssue::UnsupportedColumn { name } => {
                tf("Column {} requires an ordinary named source column for transfer.", &[&display_text(&name)])
            }
            database::SqliteTransferIssue::UnsupportedDeclaration { name, declaration } => {
                tf("Column {} with SQLite declaration {} has no supported PostgreSQL mapping.", &[&display_text(&name), &display_text(&declaration)])
            }
            database::SqliteTransferIssue::IncompatibleValue { row, name, postgres_type } => {
                tf("Source row {}, column {} cannot be copied losslessly to PostgreSQL {}.", &[&row, &display_text(&name), &postgres_type])
            }
        }),
        database::Error::InvalidExport(message) | database::Error::InvalidSchema(message) => Notice::ImportIssue(t(message).to_owned()),
        _ => Notice::ImportIssue(t("Could not read the source SQLite table. Check the file and table.").to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_validation_reports_the_column_and_row_in_turkish() {
        let _language = crate::i18n::LangGuard::set("tr");
        let issue = database::SqliteTransferIssue::IncompatibleValue { row: 2, name: "fiyat".into(), postgres_type: "BIGINT" };
        let notice = source_error(database::Error::InvalidTransfer(issue));
        assert_eq!(notice.label(), "Kaynakta 2. satırın fiyat sütunundaki değer PostgreSQL BIGINT türüne kayıpsız aktarılamıyor.");
    }
}
