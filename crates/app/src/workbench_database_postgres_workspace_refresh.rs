//! Replace a server session's catalog without replacing its SQL editors.

use std::collections::BTreeSet;

use super::*;

impl Session {
    pub(in super::super) fn replace_schema_catalog(
        &mut self,
        catalog: RemoteCatalog,
        complete: Option<&[PostgresCompletionRelation]>,
        cx: &mut Context<DatabasePage>,
    ) {
        let expanded = self.catalog_schemas.iter().filter(|group| group.expanded).map(|group| group.name.as_str()).collect::<BTreeSet<_>>();
        let mut schemas = catalog_schemas(&catalog.relations);
        for group in &mut schemas {
            group.expanded = expanded.contains(group.name.as_str());
        }
        self.catalog_schemas = schemas;
        if !catalog.more {
            self.parked_data.retain(|tab| tab.selected.as_ref().is_some_and(|object| catalog.relations.contains(object)));
            if self.data.selected.as_ref().is_some_and(|object| !catalog.relations.contains(object)) {
                self.data = self.parked_data.pop().unwrap_or_else(|| DataTab::new(0, None, cx));
            }
        }
        self.arm_new_data = false;
        for tab in std::iter::once(&mut self.data).chain(&mut self.parked_data) {
            let Some(relation) = &tab.selected else { continue };
            if let Some(table) = complete.and_then(|tables| tables.iter().find(|table| table.schema == relation.schema && table.name == relation.name)) {
                let request = &mut tab.browse.request;
                let retained = request.filters.len() + request.sorts.len();
                request.filters.retain(|filter| table.columns.contains(&filter.column));
                request.sorts.retain(|sort| table.columns.contains(&sort.column));
                if retained != request.filters.len() + request.sorts.len() {
                    request.page = 0;
                }
            }
            tab.preview = None;
            tab.data_grid.reset();
            tab.data_widths = ColumnWidths::default();
            tab.column_layout.clear();
            tab.edit = edit_ui::Editor::new(cx);
            tab.structure = super::super::structure::State::new(cx);
            tab.structure_navigation.reset();
        }
        if !self.sql_active() {
            self.view = if self.data.show_structure { WorkspaceView::Structure } else { WorkspaceView::Data };
        }
        self.catalog = catalog;
        let filter = self.filter.read(cx).text().to_owned();
        self.filter_relations(&filter);
    }
}

impl DatabasePage {
    pub(in super::super) fn load_active_postgres_document(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.postgres.session.as_ref() else {
            return;
        };
        if session.structure_active() && session.data.structure.snapshot.is_none() {
            self.load_postgres_structure(window, cx);
        } else if session.data_active()
            && session.data.preview.is_none()
            && let Some(relation) = session.data.selected.clone()
        {
            self.read_postgres_browse(session.data_identity(), relation, session.data.browse.request.clone(), window, cx);
        }
    }
}
