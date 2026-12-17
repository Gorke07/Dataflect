//! Run SQLite previews and publish results to their originating document.

use super::sql_parameters::Bindings;
use super::sql_results::{ScriptPhase, wait_for_script};
use super::sqlite_query::Attempt;
use super::*;
use database::{SqlReadMode, SqlReadOutcome, SqlScriptOutcome};
use futures::channel::oneshot;

pub(super) enum PreviewJob {
    Query(Attempt, QueryCancellation, Option<Bindings>),
    Browse(Relation, BrowseRequest),
}

enum PreviewResult {
    Query(QueryMode, String, InspectablePreview, Vec<String>),
    Parameters(Attempt, Vec<String>),
    FileChanged,
    Script(Vec<ScriptPreview>),
    Browse(BrowseRequest, InspectablePreview),
}

struct ScriptPreview {
    statement: String,
    preview: InspectablePreview,
    parameters: Vec<String>,
}

fn run_query(
    path: &Path,
    attempt: Attempt,
    token: &QueryCancellation,
    bindings: Option<Bindings>,
    on_script_start: impl FnOnce(),
) -> Result<PreviewResult, database::Error> {
    let values = bindings.as_ref().map(|bindings| &bindings.values);
    if let Some(mode) = attempt.mode() {
        let read_mode = match mode {
            QueryMode::Rows => SqlReadMode::Run,
            QueryMode::Plan => SqlReadMode::Explain,
        };
        match database::sqlite_read_with_parameters(path, attempt.sql(), read_mode, values, token)? {
            SqlReadOutcome::Preview(preview) => {
                Ok(PreviewResult::Query(mode, attempt.sql().to_owned(), preview, bindings.map(|bindings| bindings.names).unwrap_or_default()))
            }
            SqlReadOutcome::Parameters(names) => Ok(PreviewResult::Parameters(attempt, names)),
        }
    } else {
        match database::sqlite_script_with_parameters_and_started(path, attempt.sql(), values, token, on_script_start)? {
            SqlScriptOutcome::Preview(previews) => {
                let results = previews
                    .into_iter()
                    .map(|result| {
                        let statement = attempt.sql().get(result.span).ok_or(database::Error::InvalidQuery)?.to_owned();
                        Ok(ScriptPreview { statement, preview: result.preview, parameters: result.parameter_names })
                    })
                    .collect::<Result<Vec<_>, database::Error>>()?;
                Ok(PreviewResult::Script(results))
            }
            SqlScriptOutcome::Parameters(names) => Ok(PreviewResult::Parameters(attempt, names)),
        }
    }
}

impl DatabasePage {
    pub(super) fn change_sql_result(&mut self, tab_id: u64, revision: u64, action: sql_results::Action, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy
            || self.choosing_file
            || self.inline_picker.is_some()
            || !cx.global::<Settings>().database_enabled
            || !self.tabs.active().is_some_and(|tab| tab.id == tab_id && !tab.state.showing_plan)
        {
            return;
        }
        if let Some(tab) = self.tabs.get_mut(tab_id)
            && let Some(results) = &mut tab.state.results
            && results.active().output.revision == revision
            && results.apply(action)
        {
            if results.selection(true).count == 1
                && let Some(sql) = &tab.state.sql
            {
                window.focus(&sql.input.focus_handle(cx));
            }
            cx.notify();
        }
    }

    pub(super) fn preview(&mut self, tab_id: u64, path: PathBuf, job: PreviewJob, window: &mut Window, cx: &mut Context<Self>) {
        let identity = match &job {
            PreviewJob::Query(attempt, ..) => attempt.identity.clone(),
            PreviewJob::Browse(..) => {
                let Some(catalog) = self.catalog.as_ref().filter(|catalog| catalog.path == path) else { return };
                catalog.identity.clone()
            }
        };
        self.busy = true;
        self.error = None;
        self.info = None;
        self.inline_picker = None;
        if let Some(tab) = self.tabs.get_mut(tab_id) {
            tab.state.error = None;
        }
        let is_script = matches!(&job, PreviewJob::Query(attempt, ..) if attempt.mode().is_none());
        self.query_script_phase = is_script.then_some(ScriptPhase::Processing);
        let (on_start, started) = if is_script {
            let (send, receive) = oneshot::channel();
            (Some(send), Some(receive))
        } else {
            (None, None)
        };
        let mut cancellation = None;
        let title = match &job {
            PreviewJob::Query(attempt, token, _) => {
                self.query_cancel = Some(token.clone());
                cancellation = Some(token.clone());
                match attempt.mode() {
                    Some(QueryMode::Rows) => t("Query results").into(),
                    Some(QueryMode::Plan) => t("Query plan").into(),
                    None => t("Script results").into(),
                }
            }
            PreviewJob::Browse(relation, _) => relation.name.clone(),
        };
        let catalog_revision = self.catalog_revision;
        let run_started = std::time::Instant::now();
        let run = move || {
            let current_file = || SqliteFileIdentity::read(&path).ok().as_ref() == Some(&identity);
            if !current_file() {
                return Ok(PreviewResult::FileChanged);
            }
            let result = match job {
                PreviewJob::Query(attempt, token, bindings) => run_query(&path, attempt, &token, bindings, || {
                    if let Some(signal) = on_start
                        && signal.send(()).is_err()
                    {
                        crate::diagnostics::log::debug("database", format_args!("SQL script progress receiver closed before execution"));
                    }
                }),
                PreviewJob::Browse(relation, request) => {
                    database::sqlite_inspectable_relation_page(&path, &relation, &request).map(|preview| PreviewResult::Browse(request, preview))
                }
            };
            if !current_file() {
                return Ok(PreviewResult::FileChanged);
            }
            result
        };
        let task = if cancellation.is_some() { self.spawn_sql_read(run, cx) } else { cx.background_spawn(async move { run() }) };
        cx.spawn_in(window, async move |this, cx| {
            let result = if let Some(started) = started {
                wait_for_script(task, started, || {
                    this.update_in(cx, |page, _, cx| {
                        if page.catalog_revision == catalog_revision
                            && page.query_script_phase == Some(ScriptPhase::Processing)
                            && page.query_cancel.as_ref().is_some_and(|token| !token.is_cancelled())
                        {
                            page.query_script_phase = Some(ScriptPhase::Running);
                            cx.notify();
                        }
                    })
                    .ok();
                })
                .await
            } else {
                task.await
            };
            this.update_in(cx, |this, window, cx| {
                if this.catalog_revision != catalog_revision {
                    return;
                }
                this.busy = false;
                if cancellation.is_some() {
                    this.query_cancel = None;
                    this.query_script_phase = None;
                }
                if cancellation.is_some_and(|token| token.is_cancelled()) || matches!(&result, Err(database::Error::Cancelled)) {
                    this.info = Some(t("Query cancelled.").into());
                    cx.notify();
                    return;
                }
                let next_revision = &mut this.next_result_revision;
                let mut output = |title, preview, statement| {
                    let revision = *next_revision;
                    *next_revision = revision.wrapping_add(1);
                    Output::new(title, preview, statement, revision)
                };
                let elapsed = Some(run_started.elapsed());
                if let Some(tab) = this.tabs.get_mut(tab_id) {
                    match result {
                        Ok(PreviewResult::Query(mode, statement, preview, parameters)) => {
                            let mut result = output(title, preview, Some(statement.clone()));
                            result.parameters = parameters;
                            result.elapsed = elapsed.filter(|_| matches!(mode, QueryMode::Rows));
                            match mode {
                                QueryMode::Plan => {
                                    tab.state.plan = Some(GridOutput::new(result));
                                    tab.state.showing_plan = true;
                                }
                                QueryMode::Rows => {
                                    this.history.record(&statement);
                                    if tab.state.plan.as_ref().is_some_and(|plan| {
                                        !result.parameters.is_empty()
                                            || !plan.output.parameters.is_empty()
                                            || plan.output.statement.as_deref() != Some(&statement)
                                    }) {
                                        tab.state.plan = None;
                                    }
                                    if let Some(previous) = tab.state.results.as_ref().filter(|group| !group.is_script()).map(|group| &group.active().output)
                                        && previous.snapshot.preview.columns == result.snapshot.preview.columns
                                    {
                                        result.column_widths = previous.column_widths.clone();
                                    }
                                    sql_results::Results::run(&mut tab.state.results, GridOutput::new(result));
                                    tab.state.showing_plan = false;
                                }
                            }
                        }
                        Ok(PreviewResult::FileChanged) => tab.state.error = Some(t("The SQLite file changed. Open it again.").into()),
                        Ok(PreviewResult::Parameters(attempt, names)) => this.show_sqlite_parameters(tab_id, attempt, names, window, cx),
                        Ok(PreviewResult::Script(previews)) => {
                            let mut old_results = tab.state.results.take().filter(|group| group.is_script());
                            let mut previous = old_results.iter_mut().flat_map(|group| group.iter_mut());
                            let results = previews.into_iter().map(|ScriptPreview { statement, preview, parameters }| {
                                this.history.record(&statement);
                                let mut result = output(title.clone(), preview, Some(statement));
                                result.parameters = parameters;
                                // The script ran as one read, so each result shows the time of the whole script.
                                result.elapsed = elapsed;
                                if let Some(old) = previous.next() {
                                    result.inherit_column_widths(&mut old.output);
                                }
                                GridOutput::new(result)
                            });
                            tab.state.results = sql_results::Results::script(results);
                            tab.state.plan = None;
                            tab.state.showing_plan = false;
                        }
                        Ok(PreviewResult::Browse(request, preview)) => {
                            tab.state.browse = request;
                            tab.state.replace_output(output(title, preview, None));
                        }
                        Err(database::Error::InvalidQuery) if is_script => {
                            tab.state.error = Some(tf("Run up to {} read-only SQL statements in a script.", &[&database::MAX_SCRIPT_STATEMENTS]));
                        }
                        Err(database::Error::UnsupportedScriptStatement(ordinal)) => {
                            tab.state.error = Some(tf("Statement {} is unsupported in a read-only script.", &[&ordinal]));
                        }
                        Err(error) => tab.state.error = Some(sqlite_errors::message(&error)),
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }
}
