//! Export the data tab's full selection or re-run a successful read-only query into a new file.

use std::ffi::OsString;

use database::{ExportFormat, ExportSource};

use super::export_file::{self, PublishError};
use super::sql_parameters::Values;
use super::*;

#[derive(Clone, Eq, PartialEq)]
pub(super) struct ExportIntent {
    database: PathBuf,
    identity: SqliteFileIdentity,
    document: u64,
    revision: u64,
    source: ExportSource,
    parameters: Vec<String>,
}

enum ReadError {
    FileChanged,
    Sqlite(database::Error),
}

pub(super) fn format_picker(title: &'static str, cx: &mut Context<DatabasePage>) -> Entity<Picker> {
    let items = vec![
        PickItem { label: t("CSV file").into(), detail: None, keys: None },
        PickItem { label: t("JSON Lines file").into(), detail: Some(t("Supports binary values").into()), keys: None },
    ];
    cx.new(|cx| Picker::new(vec![Source::List { prefix: "", items }], title, "", None, cx))
}

pub(super) fn picked_format(pick: Pick) -> Option<ExportFormat> {
    match pick {
        Pick::Item { index: 0, .. } => Some(ExportFormat::Csv),
        Pick::Item { index: 1, .. } => Some(ExportFormat::JsonLines),
        _ => None,
    }
}

pub(super) fn export_extension(format: ExportFormat) -> &'static str {
    match format {
        ExportFormat::Csv => "csv",
        ExportFormat::JsonLines => "jsonl",
    }
}

impl DatabasePage {
    pub(super) fn export_intent(&self) -> Option<ExportIntent> {
        let catalog = self.catalog.as_ref()?;
        let tab = self.tabs.active()?;
        if tab.state.showing_plan {
            return None;
        }
        let output = tab.state.rows_output()?;
        let source = match &tab.kind {
            TabKind::Data(relation) => {
                let mut request = tab.state.browse.clone();
                request.page = 0;
                ExportSource::Relation { relation: relation.clone(), request }
            }
            TabKind::Sql => ExportSource::Query(output.statement.clone()?),
        };
        Some(ExportIntent {
            database: catalog.path.clone(),
            identity: catalog.identity.clone(),
            document: tab.id,
            revision: output.revision,
            source,
            parameters: output.parameters.clone(),
        })
    }

    pub(super) fn offer_export(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.sqlite_sql_available(cx) {
            return;
        }
        let Some(intent) = self.export_intent() else { return };
        self.error = None;
        self.info = None;
        let title = match &intent.source {
            ExportSource::Relation { request, .. } if request.search.is_some() || !request.filters.is_empty() => t("Export all matching rows"),
            ExportSource::Relation { .. } => t("Export all table rows"),
            ExportSource::Query(_) => t("Run again and export query results"),
        };
        let picker = format_picker(title, cx);
        let subscription = cx.subscribe_in(&picker, window, move |page, _, event: &PickerEvent, window, cx| {
            let format = match event {
                PickerEvent::Dismiss => None,
                PickerEvent::Confirm(pick) => {
                    let Some(format) = picked_format(*pick) else { return };
                    Some(format)
                }
                _ => return,
            };
            page.inline_picker = None;
            if let Some(format) = format {
                page.prepare_sqlite_export(intent.clone(), format, window, cx);
            } else {
                window.focus(&page.tab_focus);
            }
            cx.notify();
        });
        self.inline_picker = Some(browse::InlinePicker { picker: picker.clone(), _subscription: subscription });
        window.focus(&picker.focus_handle(cx));
        cx.notify();
    }

    fn prepare_sqlite_export(&mut self, intent: ExportIntent, format: ExportFormat, window: &mut Window, cx: &mut Context<Self>) {
        if !self.sqlite_export_current(&intent, cx) {
            return;
        }
        if intent.parameters.is_empty() {
            self.choose_export_destination(intent, format, None, window, cx);
        } else {
            self.prompt_export_parameters(
                intent.parameters.clone(),
                self.toolbar_focus[ToolbarAction::Export as usize].clone(),
                move |page, values, window, cx| page.choose_export_destination(intent, format, Some(values), window, cx),
                window,
                cx,
            );
        }
    }

    fn sqlite_export_current(&mut self, intent: &ExportIntent, cx: &App) -> bool {
        if !self.sqlite_sql_available(cx) {
            return false;
        }
        if self.export_intent().as_ref() != Some(intent) {
            self.error = Some(t("The export source changed. Choose the result again.").into());
            return false;
        }
        true
    }

    fn choose_export_destination(&mut self, intent: ExportIntent, format: ExportFormat, values: Option<Values>, window: &mut Window, cx: &mut Context<Self>) {
        if !self.sqlite_export_current(&intent, cx) {
            return;
        }
        let filename = match (&intent.source, format) {
            (ExportSource::Relation { .. }, ExportFormat::Csv) => "table-export.csv",
            (ExportSource::Relation { .. }, ExportFormat::JsonLines) => "table-export.jsonl",
            (ExportSource::Query(_), ExportFormat::Csv) => "query-results.csv",
            (ExportSource::Query(_), ExportFormat::JsonLines) => "query-results.jsonl",
        };
        let directory = intent.database.parent().unwrap_or_else(|| Path::new("."));
        self.choosing_file = true;
        let generation = self.export_generation;
        let reply = cx.prompt_for_new_path(directory, Some(filename));
        cx.spawn_in(window, async move |this, cx| {
            let reply = reply.await;
            this.update_in(cx, |page, window, cx| {
                page.choosing_file = false;
                if page.export_generation != generation || !cx.global::<Settings>().database_enabled {
                    cx.notify();
                    return;
                }
                window.focus(&page.tab_focus);
                match reply {
                    Ok(Ok(Some(mut path))) if page.sqlite_export_current(&intent, cx) => {
                        if path.extension().is_none() {
                            path.set_extension(export_extension(format));
                        }
                        page.start_export(intent, format, path, values, window, cx);
                    }
                    Ok(Err(error)) => page.error = Some(error.to_string()),
                    _ => {}
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn start_export(
        &mut self,
        intent: ExportIntent,
        format: ExportFormat,
        destination: PathBuf,
        values: Option<Values>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if intent.parameters.is_empty() != values.is_none() {
            self.error = Some(t("The export source changed. Choose the result again.").into());
            return;
        }
        self.busy = true;
        self.error = None;
        self.info = None;
        let cancellation = QueryCancellation::default();
        self.export_cancel = Some(cancellation.clone());
        let task = cx.background_spawn(async move {
            if conflicts_with_database(&intent.database, &destination).map_err(|error| error.to_string())? {
                return Err(t("Choose a destination outside the database and its journal files.").to_owned());
            }
            match export_file::publish_export(&destination, &cancellation, |writer| {
                let current_file = || SqliteFileIdentity::read(&intent.database).ok().as_ref() == Some(&intent.identity);
                if !current_file() {
                    return Err(ReadError::FileChanged);
                }
                let result = match (&intent.source, values.as_ref()) {
                    (ExportSource::Query(sql), Some(values)) => {
                        database::sqlite_export_with_parameters(&intent.database, sql, values, format, writer, &cancellation)
                    }
                    _ => database::sqlite_export(&intent.database, &intent.source, format, writer, &cancellation),
                };
                if !current_file() {
                    return Err(ReadError::FileChanged);
                }
                result.map_err(ReadError::Sqlite)
            }) {
                Ok(summary) => Ok(Some(summary.rows)),
                Err(PublishError::Cancelled | PublishError::Producer(ReadError::Sqlite(database::Error::Cancelled))) => Ok(None),
                Err(PublishError::Producer(ReadError::FileChanged)) => Err(t("The SQLite file changed. Open it again.").into()),
                Err(PublishError::Producer(ReadError::Sqlite(error))) => Err(sqlite_errors::message(&error)),
                Err(PublishError::DestinationExists) => Err(t("The export file already exists. Choose a new filename.").to_owned()),
                Err(PublishError::Io(error)) => Err(error.to_string()),
            }
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |page, _, cx| {
                page.busy = false;
                page.export_cancel = None;
                match result {
                    Ok(Some(rows)) => page.info = Some(tn("Exported {} row.", "Exported {} rows.", rows, &[])),
                    Ok(None) => page.info = Some(t("Export cancelled.").into()),
                    Err(error) => page.error = Some(error),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }
}

fn conflicts_with_database(source: &Path, destination: &Path) -> std::io::Result<bool> {
    // The resolved name covers a selected symlink. The name clicked in the UI
    // also matters because it can have its own SQLite journal files.
    let resolved = source.canonicalize()?;
    let Some(leaf) = destination.file_name() else { return Ok(false) };
    let parent = destination.parent().filter(|path| !path.as_os_str().is_empty()).unwrap_or_else(|| Path::new(".")).canonicalize()?;
    for path in [source, resolved.as_path()] {
        let Some(name) = path.file_name() else { continue };
        let source_parent = path.parent().filter(|path| !path.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
        if source_parent.canonicalize()? != parent {
            continue;
        }
        for suffix in ["", "-journal", "-wal", "-shm"] {
            let mut candidate = OsString::from(name);
            candidate.push(suffix);
            if candidate.eq_ignore_ascii_case(leaf) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_refuses_the_database_and_uncreated_sidecars() {
        let folder = tempfile::tempdir().unwrap();
        let database = folder.path().join("inventory.sqlite");
        std::fs::write(&database, "").unwrap();
        for file in ["inventory.sqlite", "inventory.sqlite-wal", "inventory.sqlite-shm", "inventory.sqlite-journal"] {
            assert!(conflicts_with_database(&database, &folder.path().join(file)).unwrap(), "{file}");
        }
        assert!(!conflicts_with_database(&database, &folder.path().join("inventory.csv")).unwrap());
    }
}
