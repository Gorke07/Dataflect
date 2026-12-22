//! Refresh server table metadata and completion together for the current session.

use std::collections::{BTreeMap, HashSet};

use super::driver::{RemoteCatalog, RemoteRelation};
use super::*;

impl DatabasePage {
    pub(in super::super) fn can_refresh_postgres_schema(&self, cx: &App) -> bool {
        self.document_switch_allowed(cx)
            && !self.postgres.comparison_open()
            && self.postgres.session.as_ref().is_some_and(|session| !session.has_pending_edits())
    }

    pub(in super::super) fn refresh_postgres_schema(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_refresh_postgres_schema(cx) {
            return;
        }
        let Some(session) = &mut self.postgres.session else { return };
        let identity = session.connection_id();
        session.schema_revision = session.schema_revision.wrapping_add(1);
        let revision = session.schema_revision;
        let (endpoint, ca, password) = (session.endpoint.clone(), session.ca.clone(), session.password.clone());
        let priority = session.data.selected.clone();
        self.postgres.completion_load = None;
        self.postgres.completion_note = None;
        session.set_completion(Arc::new(completion_matcher(&endpoint, &[], false)), cx);

        let (work, token) = self.postgres.start_work(WorkKind::RefreshingSchema);
        let task = cx.background_spawn(async move {
            let objects = driver::objects(endpoint.clone(), password.clone(), ca.as_deref(), &token)?;
            // Redis and MongoDB have no SQL catalog: their consoles complete names the app holds (`completion_matcher`).
            let completion = if endpoint.engine.has_console() {
                Ok(driver::SqlCatalog { tables: Vec::new(), truncated: false, timescale: false })
            } else {
                driver::sql_catalog(endpoint, password, ca.as_deref(), priority.as_ref(), &token)
            };
            if token.is_cancelled() {
                return Err(driver::ProbeError::Cancelled);
            }
            Ok((objects, completion))
        });
        cx.spawn_in(window, async move |page, cx| {
            let result = task.await;
            page.update_in(cx, |page, window, cx| {
                if !page.postgres.finish_work(work) || !cx.global::<Settings>().database_enabled {
                    return;
                }
                let Some(session) = page.postgres.session.as_mut().filter(|session| session.connection_id() == identity && session.schema_revision == revision)
                else {
                    return;
                };
                match result {
                    Ok((objects, completion)) => {
                        let sql_server = session.endpoint.engine == Engine::SqlServer;
                        let timescale = completion.as_ref().is_ok_and(|catalog| catalog.timescale);
                        let (tables, note) = match completion {
                            Ok(mut catalog) if sql_server => {
                                let unmatched = retain_sqlserver_completion_tables(&objects.relations, &mut catalog.tables);
                                (catalog.tables, (catalog.truncated || objects.more || unmatched).then_some(CompletionNote::Partial))
                            }
                            Ok(catalog) => {
                                let partial = catalog.truncated || objects.more;
                                let (tables, unmatched) = completion_for_objects(&objects, catalog.tables);
                                (tables, (partial || unmatched).then_some(CompletionNote::Partial))
                            }
                            Err(_) if sql_server => (Vec::new(), Some(CompletionNote::Unavailable)),
                            Err(_) => (completion_for_objects(&objects, Vec::new()).0, Some(CompletionNote::Unavailable)),
                        };
                        session.replace_schema_catalog(objects, (!sql_server && note.is_none()).then_some(tables.as_slice()), cx);
                        session.set_completion(Arc::new(completion_matcher(&session.endpoint, &tables, timescale)), cx);
                        page.postgres.completion_note = note;
                        page.postgres.notice = Some(Notice::SchemaRefreshed);
                        page.load_active_postgres_document(window, cx);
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
}

pub(super) fn retain_sqlserver_completion_tables(objects: &[RemoteRelation], completion: &mut Vec<PostgresCompletionRelation>) -> bool {
    let candidates = objects.iter().filter(|relation| relation.kind == "table").map(|relation| (relation.schema.as_str(), relation.name.as_str()));
    let candidates: HashSet<_> = candidates.collect();
    let previous_count = completion.len();
    completion.retain(|table| candidates.contains(&(table.schema.as_str(), table.name.as_str())));
    completion.len() != previous_count
}

// The companion operations have independent read windows. A completion response
// cannot publish a name absent from the refreshed tree.
fn completion_for_objects(objects: &RemoteCatalog, completion: Vec<PostgresCompletionRelation>) -> (Vec<PostgresCompletionRelation>, bool) {
    let mut extras = completion.into_iter().map(|table| ((table.schema.clone(), table.name.clone()), table)).collect::<BTreeMap<_, _>>();
    let mut missing = false;
    let tables = objects
        .relations
        .iter()
        .map(|relation| {
            let key = (relation.schema.clone(), relation.name.clone());
            extras.remove(&key).unwrap_or_else(|| {
                missing = true;
                PostgresCompletionRelation { schema: key.0, name: key.1, columns: Vec::new(), unqualified_visible: false }
            })
        })
        .collect();
    (tables, missing || !extras.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sqlserver_refresh_keeps_only_completion_tables_also_in_the_browser() {
        let relation = |name: &str, kind: &str| RemoteRelation { schema: "dbo".into(), name: name.into(), kind: kind.into() };
        let metadata =
            |name: &str| PostgresCompletionRelation { schema: "dbo".into(), name: name.into(), columns: vec!["id".into()], unqualified_visible: false };
        let objects = [relation("normal", "table"), relation("browser_only", "table"), relation("view", "view")];
        let mut completion = vec![metadata("normal"), metadata("view"), metadata("dropped")];
        assert!(retain_sqlserver_completion_tables(&objects, &mut completion));
        assert_eq!(completion.iter().map(|table| table.name.as_str()).collect::<Vec<_>>(), ["normal"]);
        assert!(!retain_sqlserver_completion_tables(&objects, &mut completion));
    }

    #[test]
    fn schema_refresh_drops_stale_completion_and_keeps_fresh_exact_tree_names() {
        let relation = |schema: &str, name: &str| RemoteRelation { schema: schema.into(), name: name.into(), kind: "table".into() };
        let metadata = |schema: &str, name: &str| PostgresCompletionRelation {
            schema: schema.into(),
            name: name.into(),
            columns: vec!["new-column".into()],
            unqualified_visible: true,
        };
        let objects = RemoteCatalog { relations: vec![relation("public", "Exact"), relation("local", "New")], more: false, timescale: Vec::new() };
        let (tables, partial) = completion_for_objects(&objects, vec![metadata("public", "Exact"), metadata("public", "exact"), metadata("public", "Removed")]);
        assert!(partial);
        assert_eq!(tables.iter().map(|table| table.name.as_str()).collect::<Vec<_>>(), ["Exact", "New"]);
        assert_eq!(tables[0].columns, ["new-column"]);
        assert!(tables[0].unqualified_visible);
        assert!(tables[1].columns.is_empty());
        assert!(!tables[1].unqualified_visible);
        assert!(!completion_for_objects(&objects, vec![metadata("local", "New"), metadata("public", "Exact")]).1);
    }
}
