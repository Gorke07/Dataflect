//! Export a server Data tab or the statement behind its last successful SQL result.

use database::ExportFormat;
use gpui::EntityId;

use super::super::export::{export_extension, format_picker, picked_format};
use super::super::export_file::{PublishError, publish_export};
use super::super::sql_parameters::Values;
use super::workspace::Session;
use super::*;
use driver::{BrowseRequest, ExportSource, ProbeError, RemoteRelation};

#[derive(Clone, Eq, PartialEq)]
struct Intent {
    connection: EntityId,
    document: u64,
    selection: Selection,
}

#[derive(Clone, Eq, PartialEq)]
enum Selection {
    Relation { relation: RemoteRelation, browse: BrowseRequest },
    Query { statement: String, parameters: Vec<String>, revision: u64 },
}

impl Intent {
    fn snapshot(session: &Session) -> Option<Self> {
        let (document, selection) = if session.sql_active() {
            let (statement, parameters, revision) = session.sql.query_for_export()?;
            (session.sql.tab_id, Selection::Query { statement: statement.to_owned(), parameters: parameters.to_vec(), revision })
        } else {
            let browse = session.data.browse.request.clone();
            (session.data.id, Selection::Relation { relation: session.data.selected.clone()?, browse })
        };
        Some(Self { connection: session.connection_id(), document, selection })
    }
}

impl Selection {
    fn title(&self) -> &'static str {
        match self {
            // A MongoDB grid's search box is its filter document.
            Self::Relation { relation, browse } if driver::mongodb::KINDS.contains(&relation.kind.as_str()) && browse.search.is_some() => {
                t("Export all matching documents")
            }
            Self::Relation { relation, .. } if driver::mongodb::KINDS.contains(&relation.kind.as_str()) => t("Export all documents"),
            Self::Relation { browse, .. } if browse.search.is_some() || !browse.filters.is_empty() => t("Export all matching rows"),
            // A Redis key: its whole value, every element.
            Self::Relation { relation, .. } if driver::redis::KINDS.contains(&relation.kind.as_str()) => t("Export the whole key"),
            Self::Relation { .. } => t("Export all table rows"),
            Self::Query { .. } => t("Run again and export query results"),
        }
    }

    fn source<'a>(&'a self, values: Option<&'a Values>) -> ExportSource<'a> {
        match self {
            Self::Relation { relation, browse } => ExportSource::Relation { relation, browse },
            Self::Query { statement, .. } => match values {
                Some(values) => ExportSource::BoundQuery { sql: statement, values },
                None => ExportSource::Query(statement),
            },
        }
    }

    fn filename(&self, format: ExportFormat) -> String {
        let stem = match self {
            Self::Relation { .. } => "table-export",
            Self::Query { .. } => "query-results",
        };
        format!("{stem}.{}", export_extension(format))
    }
}

impl DatabasePage {
    pub(in crate::workbench::database_glue) fn can_export_postgres(&self, cx: &App) -> bool {
        self.document_switch_allowed(cx)
            && !self.postgres.comparison_open()
            && self.postgres.session.as_ref().is_some_and(|session| {
                if session.sql_active() {
                    session.sql.query_for_export().is_some()
                } else {
                    session.data_active()
                        && session.data.preview.is_some()
                        && session.data.selected.as_ref().is_some_and(|relation| exports_every_relation(session.endpoint.engine) || relation.kind == "table")
                        && !session.data.edit.has_pending()
                }
            })
    }

    pub(in crate::workbench::database_glue) fn offer_postgres_export(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_export_postgres(cx) {
            return;
        }
        let Some(intent) = self.postgres.session.as_ref().and_then(Intent::snapshot) else { return };
        let picker = format_picker(intent.selection.title(), cx);
        let focus = self.toolbar_focus[ToolbarAction::ExportRemote as usize].clone();
        self.postgres.notice = None;
        self.set_postgres_picker_with_focus(
            picker,
            Some(focus),
            move |page, _, pick, window, cx| {
                let Some(format) = picked_format(pick) else { return };
                page.postgres.picker = None;
                page.prepare_postgres_export(intent.clone(), format, window, cx);
            },
            window,
            cx,
        );
    }

    fn postgres_export_current(&mut self, intent: &Intent, cx: &App) -> bool {
        if !self.can_export_postgres(cx) {
            return false;
        }
        if self.postgres.session.as_ref().and_then(Intent::snapshot).as_ref() != Some(intent) {
            self.postgres.notice = Some(Notice::ExportSourceChanged);
            return false;
        }
        true
    }

    fn prepare_postgres_export(&mut self, intent: Intent, format: ExportFormat, window: &mut Window, cx: &mut Context<Self>) {
        if !self.postgres_export_current(&intent, cx) {
            cx.notify();
            return;
        }
        if let Selection::Query { parameters, .. } = &intent.selection
            && !parameters.is_empty()
        {
            self.prompt_export_parameters(
                parameters.clone(),
                self.toolbar_focus[ToolbarAction::ExportRemote as usize].clone(),
                move |page, values, window, cx| page.choose_postgres_export_destination(intent, format, Some(values), window, cx),
                window,
                cx,
            );
            return;
        }
        self.choose_postgres_export_destination(intent, format, None, window, cx);
    }

    fn choose_postgres_export_destination(
        &mut self,
        intent: Intent,
        format: ExportFormat,
        values: Option<Values>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.postgres_export_current(&intent, cx) {
            cx.notify();
            return;
        }
        let directory = dirs::download_dir().or_else(dirs::home_dir).unwrap_or_else(|| PathBuf::from("."));
        let filename = intent.selection.filename(format);
        self.choosing_file = true;
        let generation = self.export_generation;
        let reply = cx.prompt_for_new_path(&directory, Some(&filename));
        cx.spawn_in(window, async move |this, cx| {
            let reply = reply.await;
            this.update_in(cx, |page, window, cx| {
                page.choosing_file = false;
                if page.export_generation == generation && page.postgres_export_current(&intent, cx) {
                    window.focus(&page.toolbar_focus[ToolbarAction::ExportRemote as usize]);
                    match reply {
                        Ok(Ok(Some(mut path))) => {
                            if path.extension().is_none() {
                                path.set_extension(export_extension(format));
                            }
                            page.start_postgres_export(intent, format, path, values, window, cx);
                        }
                        Ok(Err(_)) => page.postgres.notice = Some(Notice::ExportFileFailed),
                        _ => {}
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn start_postgres_export(
        &mut self,
        intent: Intent,
        format: ExportFormat,
        destination: PathBuf,
        values: Option<Values>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let requires_values = matches!(&intent.selection, Selection::Query { parameters, .. } if !parameters.is_empty());
        if requires_values != values.is_some() {
            self.postgres.notice = Some(Notice::ExportSourceChanged);
            return;
        }
        let Some(session) = self.postgres.session.as_ref().filter(|session| Intent::snapshot(session).as_ref() == Some(&intent)) else { return };
        let (endpoint, ca, password) = (session.endpoint.clone(), session.ca.clone(), session.password.clone());
        let (id, cancellation) = self.postgres.start_work(WorkKind::Exporting);
        window.focus(&self.toolbar_focus[ToolbarAction::ProbePostgres as usize]);
        let task = cx.background_spawn(async move {
            publish_export(&destination, &cancellation, |writer| {
                driver::export(endpoint, password, ca.as_deref(), intent.selection.source(values.as_ref()), format, writer, &cancellation)
            })
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |page, window, cx| {
                if !page.postgres.finish_work(id) {
                    return;
                }
                page.postgres.notice = Some(match result {
                    Ok(rows) => Notice::Exported(tn("Exported {} row.", "Exported {} rows.", rows, &[])),
                    Err(PublishError::Cancelled | PublishError::Producer(ProbeError::Cancelled)) => Notice::ExportCancelled,
                    Err(PublishError::DestinationExists) => Notice::ExportDestinationExists,
                    Err(PublishError::Io(_) | PublishError::Producer(ProbeError::OutputFailed)) => Notice::ExportFileFailed,
                    Err(PublishError::Producer(error)) => Notice::Failed(error),
                });
                if page.toolbar_focus[ToolbarAction::ProbePostgres as usize].is_focused(window) && page.can_export_postgres(cx) {
                    window.focus(&page.toolbar_focus[ToolbarAction::ExportRemote as usize]);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
}

#[cfg(test)]
#[path = "workbench_database_postgres_export_tests.rs"]
mod tests;

/// Whether the companion exports views and materialized views (and ClickHouse dictionaries) as well as tables:
/// PostgreSQL, MySQL, CockroachDB, ClickHouse and DuckDB (tables and views) do, Redis exports every key it lists and
/// MongoDB every collection, view and time series collection; SQL Server exports tables only.
pub(super) fn exports_every_relation(engine: Engine) -> bool {
    engine.supports_full_workspace() || matches!(engine, Engine::Cockroach | Engine::ClickHouse | Engine::DuckDb | Engine::Redis | Engine::MongoDb)
}
