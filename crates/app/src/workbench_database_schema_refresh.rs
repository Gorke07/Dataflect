//! Refresh active SQLite schema and route server refresh actions.

use super::*;

impl DatabasePage {
    pub(super) fn load_completion(&mut self, catalog: &Catalog, cx: &mut Context<Self>) {
        // Table names are already available. The schema read can finish after the editor becomes usable.
        let relations: Arc<[_]> = catalog.relations.iter().map(|relation| CompletionRelation { name: relation.name.clone(), columns: Vec::new() }).collect();
        self.set_completion_catalog(relations, cx);
        let path = catalog.path.clone();
        let revision = self.catalog_revision;
        let task = cx.background_spawn(async move { database::sqlite_completion_catalog(&path) });
        // Replacing this task also stops a previous file's catalog from reaching the editor.
        self.completion_load = Some(cx.spawn(async move |this, cx| {
            if let Ok(completion) = task.await {
                this.update(cx, |page, cx| {
                    if page.catalog_revision == revision && !page.sqlite_schema_refresh {
                        page.set_completion_catalog(completion.into(), cx);
                    }
                })
                .ok();
            }
        }));
    }

    fn set_completion_catalog(&mut self, catalog: Arc<[CompletionRelation]>, cx: &mut Context<Self>) {
        for tab in self.tabs.tabs() {
            if let Some(sql) = &tab.state.sql {
                sql.input.update(cx, |field, cx| field.set_sqlite_completion_catalog(Some(catalog.clone()), cx));
            }
        }
        self.completion_catalog = Some(catalog);
    }
}

impl DatabasePage {
    pub(super) fn can_refresh_database_schema(&self, cx: &App) -> bool {
        if self.busy || self.choosing_file || self.saved_query_picker_open() || !cx.global::<Settings>().database_enabled {
            return false;
        }
        if self.postgres.connected() {
            self.can_refresh_postgres_schema(cx)
        } else {
            self.catalog.is_some() && !self.postgres.running() && !self.sqlite_edit_navigation_blocked() && !self.sqlite_import_blocks_navigation()
        }
    }

    pub(super) fn refresh_database_schema(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_refresh_database_schema(cx) {
            return;
        }
        if self.postgres.connected() {
            self.refresh_postgres_schema(window, cx);
            return;
        }
        let Some(catalog) = &self.catalog else { return };
        let path = catalog.path.clone();
        let identity = catalog.identity.clone();
        let revision = self.catalog_revision;
        self.sqlite_schema_refresh = true;
        self.busy = true;
        self.error = None;
        self.info = None;
        self.completion_load = None;
        self.set_completion_catalog(Arc::from([]), cx);
        let task_path = path.clone();
        let task = cx.background_spawn(async move {
            let is_current = || SqliteFileIdentity::read(&task_path).ok().as_ref() == Some(&identity);
            if !is_current() {
                return Err(t("The SQLite file changed. Open it again.").to_string());
            }
            let result = database::sqlite_relations_and_completion(&task_path).map_err(|error| sqlite_errors::message(&error))?;
            if !is_current() {
                return Err(t("The SQLite file changed. Open it again.").to_string());
            }
            Ok(result)
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |page, window, cx| {
                if !page.sqlite_schema_refresh {
                    return;
                }
                page.sqlite_schema_refresh = false;
                page.busy = false;
                let current = page.catalog_revision == revision
                    && page.catalog.as_ref().is_some_and(|catalog| catalog.path == path)
                    && !page.postgres.connected()
                    && !page.postgres.running()
                    && cx.global::<Settings>().database_enabled;
                if current {
                    match result {
                        Ok(catalog) => page.apply_sqlite_schema_refresh(catalog, window, cx),
                        Err(error) => page.error = Some(tf("Could not refresh the database schema. {}", &[&error])),
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn apply_sqlite_schema_refresh(&mut self, catalog: database::CatalogRefresh, window: &mut Window, cx: &mut Context<Self>) {
        let database::CatalogRefresh { relations, more_relations, completion, completion_complete } = catalog;
        let active_structure = self.tabs.active().filter(|tab| tab.state.structure.visible()).map(|tab| tab.id);
        let tab_count = self.tabs.tabs().len();
        let open = self
            .tabs
            .tabs()
            .iter()
            .filter_map(|tab| match &tab.kind {
                TabKind::Data(relation) => Some((tab.id, relation.clone())),
                TabKind::Sql => None,
            })
            .collect::<Vec<_>>();
        for (id, relation) in open {
            if !more_relations && !relations.contains(&relation) {
                self.tabs.close(id);
            } else if let Some(tab) = self.tabs.get_mut(id) {
                if completion_complete && let Some(entry) = completion.iter().find(|entry| entry.name == relation.name) {
                    revalidate_browse(&mut tab.state.browse, &entry.columns);
                }
                tab.state.output = None;
                tab.state.error = None;
                tab.state.edit = None;
                tab.state.structure = schema_view::Structure::Data;
            }
        }
        self.clear_sqlite_parameters();
        self.catalog_revision = self.catalog_revision.wrapping_add(1);
        if let Some(catalog) = &mut self.catalog {
            catalog.relations = relations;
            catalog.more_relations = more_relations;
        }
        self.set_completion_catalog(completion.into(), cx);
        self.filter_relations(cx);
        if self.tabs.tabs().len() != tab_count {
            self.reveal_active_sqlite_tab();
        }
        self.info = Some(t("Schema refreshed.").into());
        if self.tabs.active().is_some_and(|tab| matches!(tab.kind, TabKind::Data(_))) {
            self.refresh_sqlite_data(window, cx);
        }
        if active_structure.is_some() && self.tabs.active().map(|tab| tab.id) == active_structure {
            self.toggle_structure(window, cx);
        }
    }

    pub(super) fn select_tab_with_preview(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        self.select_tab(id, cx);
        if self.tabs.active().is_some_and(|tab| tab.id == id) {
            self.load_active_sqlite_preview(window, cx);
        }
    }

    pub(super) fn load_active_sqlite_preview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.tabs.active().is_some_and(|tab| matches!(tab.kind, TabKind::Data(_)) && tab.state.output.is_none()) {
            self.refresh_sqlite_data(window, cx);
        }
    }
}

fn revalidate_browse(request: &mut BrowseRequest, columns: &[String]) {
    let previous = (request.filters.len(), request.sorts.len());
    request.filters.retain(|filter| columns.contains(&filter.column));
    request.sorts.retain(|sort| columns.contains(&sort.column));
    if previous != (request.filters.len(), request.sorts.len()) {
        request.page = 0;
    }
}
