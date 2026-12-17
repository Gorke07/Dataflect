//! SQLite SQL editor lifetimes across file switches.

use super::drafts::{Draft, Drafts, MAX_BYTES};
use super::*;

impl DatabasePage {
    pub(super) fn add_sqlite_draft(&mut self, number: usize, text: &str, window: &mut Window, cx: &mut Context<Self>) -> Option<u64> {
        let catalog = self.completion_catalog.clone();
        let input = cx.new(|cx| {
            let mut field = TextField::new(t("Enter read-only SQL"), cx).code_input().with_tab_stop().with_database_sql_accessibility();
            field.set_sqlite_completion_catalog(catalog, cx);
            if !text.is_empty() {
                field.set_text_at_end(text, cx);
            }
            field
        });
        let subscription = cx.subscribe_in(&input, window, |this, field, event: &FieldEvent, window, cx| match event {
            FieldEvent::Submit if this.active_sql() == Some(field) => this.run_sql(window, cx),
            FieldEvent::Changed if this.active_sql() == Some(field) => {
                if let Some(tab_id) = this.tabs.active().map(|tab| tab.id) {
                    this.clear_sqlite_tab_parameters(tab_id);
                    this.clear_sql_check(field.entity_id(), cx);
                }
            }
            _ => {}
        });
        let observer = cx.observe(&input, |page, field, cx| {
            if page.active_sql() == Some(&field) {
                cx.notify();
            }
        });
        let id = self.tabs.open_sql(TabState {
            sql: Some(SqlField { input, _subscription: subscription, _observer: observer, number, results: sql_results::Controls::new(cx), parameters: None }),
            ..Default::default()
        })?;
        self.next_sql_number = self.next_sql_number.max(number + 1);
        self.reveal_active_sqlite_tab();
        Some(id)
    }

    pub(super) fn install_sqlite_catalog(&mut self, catalog: Catalog, window: &mut Window, cx: &mut Context<Self>) {
        self.postgres.stop(cx);
        self.sql_check = None;
        let same_file = self.catalog.as_ref().is_some_and(|previous| previous.identity == catalog.identity);
        let same_path = self.catalog.as_ref().is_some_and(|previous| previous.path == catalog.path);
        let drafts = if same_file { None } else { self.sqlite_drafts.take(&catalog.identity) };
        if !same_file || !same_path {
            self.history.clear();
        }
        if same_file {
            for tab in self.tabs.retain_sql() {
                tab.state.output = None;
                tab.state.results = None;
                tab.state.plan = None;
                tab.state.showing_plan = false;
                tab.state.error = None;
                if let Some(editor) = &mut tab.state.sql {
                    editor.parameters = None;
                }
                tab.state.grid_x = gpui::ScrollHandle::new();
                tab.state.grid_y = UniformListScrollHandle::new();
            }
        } else {
            self.sidebar.sqlite_collapsed = false;
            self.park_sqlite_drafts(cx);
            self.tabs.clear();
            self.next_sql_number = 1;
        }
        self.catalog_revision = self.catalog_revision.wrapping_add(1);
        self.load_completion(&catalog, cx);
        self.catalog = Some(catalog);
        self.saved_query_notice = None;
        if let Some(drafts) = drafts {
            self.restore_sqlite_drafts(drafts, window, cx);
        } else if self.tabs.tabs().is_empty() {
            self.new_sql(window, cx);
        }
        self.reveal_active_sqlite_tab();
        self.filter.update(cx, |field, cx| field.set_text("", cx));
        self.filter_relations(cx);
    }

    fn park_sqlite_drafts(&mut self, cx: &App) {
        let Some(key) = self.catalog.as_ref().map(|catalog| catalog.identity.clone()) else { return };
        let active_id = self.tabs.active().map(|tab| tab.id);
        let mut drafts = Drafts { active: None, tabs: Vec::new() };
        let mut bytes = 0;
        for tab in self.tabs.tabs() {
            let Some(sql) = &tab.state.sql else { continue };
            let text = sql.input.read(cx).text();
            if text.trim().is_empty() {
                continue;
            }
            bytes += text.len();
            if bytes > MAX_BYTES {
                return;
            }
            if active_id == Some(tab.id) {
                drafts.active = Some(drafts.tabs.len());
            }
            drafts.tabs.push(Draft { number: sql.number, text: text.to_owned() });
        }
        self.sqlite_drafts.park(key, drafts);
    }

    fn restore_sqlite_drafts(&mut self, drafts: Drafts, window: &mut Window, cx: &mut Context<Self>) {
        let mut active = None;
        for (index, draft) in drafts.tabs.into_iter().enumerate() {
            let id = self.add_sqlite_draft(draft.number, &draft.text, window, cx);
            if index == drafts.active.unwrap_or_default() {
                active = id;
            }
        }
        if let Some(id) = active {
            self.tabs.select(id);
        }
        if let Some(field) = self.active_sql() {
            window.focus(&field.focus_handle(cx));
        }
    }
}
