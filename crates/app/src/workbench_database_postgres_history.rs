//! Exact history of successful SQL runs for one server session.

use super::*;
use crate::workbench::database_glue::history::{QueryHistory, history_detail, history_label};

pub(in crate::workbench::database_glue::postgres) struct History {
    queries: QueryHistory,
    revision: u64,
    focus: FocusHandle,
}

impl History {
    pub(in crate::workbench::database_glue::postgres) fn new(cx: &mut Context<DatabasePage>) -> Self {
        Self { queries: QueryHistory::default(), revision: 0, focus: cx.focus_handle() }
    }

    pub(in crate::workbench::database_glue::postgres) fn record(&mut self, sql: &str) {
        self.queries.record(sql);
        self.revision = self.revision.wrapping_add(1);
    }

    pub(in crate::workbench::database_glue::postgres) fn entries(&self) -> &[String] {
        self.queries.entries()
    }
}

pub(super) fn button(session: &Session, available: bool, p: &Palette, cx: &mut Context<DatabasePage>) -> impl IntoElement {
    let id = "postgres-query-history";
    let label = t("Query history…");
    let focus = &session.history.focus;
    let identity = session.sql.field.entity_id();
    let enabled = available && !session.history.entries().is_empty();
    let mut semantic = Control::new(t("Database Manager"), id, accesskit::Role::Button, label).focus(focus.clone());
    semantic.disabled = !enabled;
    let activate = move |page: &mut DatabasePage, window: &mut Window, cx: &mut Context<DatabasePage>| {
        page.open_postgres_query_history(identity, window, cx);
    };
    if enabled {
        semantic = semantic.on_entity(cx.entity().downgrade(), activate);
    }
    div()
        .id(id)
        .debug_selector(move || id.into())
        .relative()
        .track_focus(&focus.clone().tab_stop(enabled))
        .h(px(26.))
        .w(px(26.))
        .justify_center()
        .flex_none()
        .flex()
        .items_center()
        .border_1()
        .border_color(c(p.border))
        .rounded(px(theme::radius::SM))
        .focus(|button| button.border_color(c(p.accent)))
        .child(control(semantic))
        .child(ui::icon("history", 14., if enabled { p.text } else { p.text_muted }))
        .tooltip(move |_, cx| cx.new(|_| Tooltip(label.into())).into())
        .when_else(
            enabled,
            |button| {
                button
                    .cursor_pointer()
                    .hover(|button| button.bg(c(p.surface_hover)))
                    .on_click(cx.listener(move |page, event: &gpui::ClickEvent, window, cx| {
                        if !event.is_keyboard() {
                            activate(page, window, cx);
                        }
                    }))
                    .on_key_down(cx.listener(move |page, event: &gpui::KeyDownEvent, window, cx| {
                        if !event.is_held && !event.keystroke.modifiers.modified() && matches!(event.keystroke.key.as_str(), "enter" | "space") {
                            cx.stop_propagation();
                            activate(page, window, cx);
                        }
                    }))
            },
            |button| button.text_color(c(p.text_muted)),
        )
}

impl DatabasePage {
    fn postgres_history_session(&self, identity: gpui::EntityId, cx: &App) -> Option<&Session> {
        if !cx.global::<Settings>().database_enabled || self.choosing_file || self.postgres.running() {
            return None;
        }
        self.postgres.session.as_ref().filter(|session| session.sql_active() && session.sql.field.entity_id() == identity)
    }

    fn set_postgres_history_picker(
        &mut self,
        picker: Entity<Picker>,
        identity: gpui::EntityId,
        mut confirm: impl FnMut(&mut Self, Pick, &mut Window, &mut Context<Self>) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let subscription = cx.subscribe_in(&picker, window, move |page, picker, event: &PickerEvent, window, cx| {
            if page.postgres.picker.as_ref().is_none_or(|active| &active.picker != picker) {
                return;
            }
            match event {
                PickerEvent::Confirm(pick) => {
                    page.postgres.picker = None;
                    if let Some(editor) = page.postgres_history_session(identity, cx) {
                        window.focus(&editor.sql.field.focus_handle(cx));
                        confirm(page, *pick, window, cx);
                    }
                    cx.notify();
                }
                PickerEvent::Dismiss => {
                    page.postgres.picker = None;
                    if let Some(editor) = page.postgres_history_session(identity, cx) {
                        window.focus(&editor.sql.field.focus_handle(cx));
                    }
                    cx.notify();
                }
                _ => {}
            }
        });
        window.focus(&picker.focus_handle(cx));
        self.postgres.picker = Some(browse::InlinePicker { picker, _subscription: subscription });
        cx.notify();
    }

    fn open_postgres_query_history(&mut self, identity: gpui::EntityId, window: &mut Window, cx: &mut Context<Self>) {
        if self.postgres.picker.is_some() {
            return;
        }
        let Some(editor) = self.postgres_history_session(identity, cx) else { return };
        let revision = editor.history.revision;
        let entries = editor.history.entries();
        if entries.is_empty() {
            return;
        }
        let items = entries.iter().map(|sql| pick_item(&history_label(sql), history_detail(sql))).collect();
        let picker = cx.new(|cx| Picker::new(vec![Source::List { prefix: "", items }], t("Choose a previous query"), "", None, cx));
        self.set_postgres_history_picker(
            picker,
            identity,
            move |page, pick, window, cx| {
                let Pick::Item { source: 0, index } = pick else { return };
                if let Some(editor) = page.postgres_history_session(identity, cx).filter(|editor| editor.history.revision == revision)
                    && let Some(statement) = editor.history.entries().get(index).cloned()
                {
                    page.use_postgres_history_query(identity, statement, window, cx);
                }
            },
            window,
            cx,
        );
    }

    fn use_postgres_history_query(&mut self, identity: gpui::EntityId, statement: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = self.postgres_history_session(identity, cx) else { return };
        let draft = editor.sql.field.read(cx).text();
        let replace = !draft.is_empty();
        let draft = draft.to_owned();
        let items = vec![pick_item(t("Copy SQL"), None), pick_item(if replace { t("Replace current SQL draft") } else { t("Load into SQL editor") }, None)];
        let picker = cx.new(|cx| Picker::new(vec![Source::List { prefix: "", items }], t("Use previous query"), "", None, cx));
        self.set_postgres_history_picker(
            picker,
            identity,
            move |page, pick, _, cx| match pick {
                Pick::Item { source: 0, index: 0 } => {
                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(statement.clone()));
                }
                Pick::Item { source: 0, index: 1 } => {
                    let Some(editor) = page.postgres_history_session(identity, cx) else { return };
                    let field = editor.sql.field.clone();
                    if field.read(cx).text() == draft {
                        field.update(cx, |field, cx| {
                            if statement.chars().count() <= ext_manifest::limits::UI_TEXT_LEN {
                                field.apply_code_format(&statement, cx);
                            } else {
                                field.set_text(&statement, cx);
                            }
                        });
                    }
                }
                _ => {}
            },
            window,
            cx,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn server_query_history_can_be_used_from_the_keyboard(cx: &mut gpui::TestAppContext) {
        let _english = crate::i18n::LangGuard::set("en");
        let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
        cx.simulate_resize(gpui::size(px(660.), px(780.)));
        workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
        let page = workbench.read_with(cx, |workbench, _| match workbench.tabs.page.clone() {
            Some(Page::Database(page)) => page,
            _ => panic!("Database Manager did not open"),
        });
        let draft = "SELECT 42";
        page.update_in(cx, |page, window, cx| {
            page.postgres.session = Some(Session::new(
                Endpoint::parse("reader@localhost inventory").expect("fixture endpoint"),
                None,
                String::new(),
                driver::RemoteCatalog { relations: Vec::new(), more: false, timescale: Vec::new() },
                None,
                window,
                cx,
            ));
            page.open_remote_saved_query(draft, window, cx);
        });
        let paint = |cx: &mut gpui::VisualTestContext| {
            cx.run_until_parked();
            cx.update(|window, cx| window.draw(cx).clear());
        };
        let click = |cx: &mut gpui::VisualTestContext, selector| {
            let center = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is not painted")).center();
            cx.simulate_click(center, gpui::Modifiers::none());
            paint(cx);
        };
        let history_focused =
            |cx: &mut gpui::VisualTestContext| page.update_in(cx, |page, window, _| page.postgres.session.as_ref().unwrap().history.focus.is_focused(window));
        let no_picker = |cx: &mut gpui::VisualTestContext| page.read_with(cx, |page, _| page.postgres.picker.is_none());

        paint(cx);
        click(cx, "postgres-query-history");
        assert!(no_picker(cx), "empty history is disabled");
        click(cx, "postgres-sql-results-sash");
        cx.simulate_keystrokes("shift-tab");
        assert!(!history_focused(cx), "Tab navigation skips disabled history");
        let snapshot = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx));
        assert!(
            snapshot
                .to_tree()
                .nodes
                .iter()
                .any(|(_, node)| { node.label() == Some("Query history…") && node.is_disabled() && !node.supports_action(accesskit::Action::Click) })
        );

        page.update(cx, |page, cx| {
            page.postgres.session.as_mut().unwrap().history.record("SELECT 1");
            cx.notify();
        });
        paint(cx);
        for key in ["enter", "space"] {
            click(cx, "postgres-sql-results-sash");
            cx.simulate_keystrokes("shift-tab");
            paint(cx);
            assert!(history_focused(cx), "Shift-Tab reaches enabled history from the divider");
            cx.simulate_keystrokes("tab shift-tab");
            paint(cx);
            assert!(history_focused(cx), "Tab leaves the button and Shift-Tab returns");
            cx.simulate_keystrokes(key);
            let opened = page.read_with(cx, |page, _| page.postgres.picker.as_ref().expect("the key opens history").picker.clone());
            cx.simulate_event(gpui::KeyUpEvent { keystroke: gpui::Keystroke::parse(key).expect("valid activation key") });
            paint(cx);
            page.update_in(cx, |page, window, cx| {
                let picker = &page.postgres.picker.as_ref().expect("activation opens the history picker").picker;
                assert_eq!(picker, &opened, "key release cannot open a second picker");
                assert_eq!(picker.read(cx).a11y_view(8, window).placeholder, "Choose a previous query");
                assert!(picker.focus_handle(cx).is_focused(window));
            });
            cx.simulate_keystrokes("escape");
            paint(cx);
            assert!(no_picker(cx), "Escape closes the one opened picker");
            page.update_in(cx, |page, window, cx| {
                let field = &page.postgres.session.as_ref().unwrap().sql.field;
                assert_eq!(field.read(cx).text(), draft);
                assert!(field.focus_handle(cx).is_focused(window), "Escape restores focus to the unchanged SQL draft");
            });
        }
    }

    #[gpui::test]
    fn server_query_history_copies_exact_sql_and_preserves_results_and_connection_scope(cx: &mut gpui::TestAppContext) {
        let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
        cx.simulate_resize(gpui::size(px(1280.), px(800.)));
        workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
        let page = workbench.read_with(cx, |workbench, _| match workbench.tabs.page.clone() {
            Some(Page::Database(page)) => page,
            _ => panic!("Database Manager did not open"),
        });
        let new_session = |window: &mut Window, cx: &mut Context<DatabasePage>| {
            Session::new(
                Endpoint::parse_for(Engine::Mysql, "reader@localhost inventory").expect("fixture address is valid"),
                None,
                String::new(),
                driver::RemoteCatalog { relations: Vec::new(), more: false, timescale: Vec::new() },
                None,
                window,
                cx,
            )
        };
        let exact = " \nSELECT 'İstanbul' AS city;\n";
        let unsaved = "SELECT 999";
        let preview = Preview { columns: vec!["one".into()], rows: vec![vec![database::Cell::Integer(1)]], more_rows: false, hidden_columns: 0 };
        page.update_in(cx, |page, window, cx| {
            let mut session = new_session(window, cx);
            let owner = session.sql.field.entity_id();
            session.set_sql_result(owner, SqlMode::Run, preview.clone(), "SELECT 1".into(), Vec::new());
            session.set_sql_result(owner, SqlMode::Run, preview.clone(), exact.into(), Vec::new());
            session.set_sql_result(owner, SqlMode::Explain, preview.clone(), "SELECT 2".into(), Vec::new());
            session.sql.field.update(cx, |field, cx| field.set_text(unsaved, cx));
            page.postgres.session = Some(session);
            cx.notify();
        });
        cx.run_until_parked();
        let click = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
            let center = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is not painted")).center();
            cx.simulate_click(center, gpui::Modifiers::none());
            cx.run_until_parked();
        };
        let keys = |cx: &mut gpui::VisualTestContext, keys: &str| {
            cx.simulate_keystrokes(keys);
            cx.run_until_parked();
        };
        click(cx, "postgres-document-1");
        click(cx, "postgres-query-history");
        keys(cx, "enter");
        keys(cx, "enter");
        assert_eq!(cx.read_from_clipboard().and_then(|item| item.text()).as_deref(), Some(exact));
        assert!(page.read_with(cx, |page, cx| {
            let session = page.postgres.session.as_ref().unwrap();
            session.sql.field.read(cx).text() == unsaved
                && session.sql.preview_for_test() == Some((SqlMode::Explain, &preview))
                && session.history.entries() == [exact, "SELECT 1"]
                && !page.postgres.running()
        }));

        click(cx, "postgres-query-history");
        keys(cx, "enter");
        keys(cx, "down enter");
        assert!(page.read_with(cx, |page, cx| {
            let session = page.postgres.session.as_ref().unwrap();
            session.sql.field.read(cx).text() == exact && session.sql.preview_for_test() == Some((SqlMode::Explain, &preview)) && !page.postgres.running()
        }));
        keys(cx, if cfg!(target_os = "macos") { "cmd-z" } else { "ctrl-z" });
        assert!(page.read_with(cx, |page, cx| page.postgres.session.as_ref().unwrap().sql.field.read(cx).text() == unsaved));

        click(cx, "postgres-query-history");
        page.update_in(cx, |page, window, cx| {
            page.postgres.session = Some(new_session(window, cx));
            cx.notify();
        });
        cx.run_until_parked();
        keys(cx, "enter");
        assert!(page.read_with(cx, |page, cx| {
            let session = page.postgres.session.as_ref().unwrap();
            session.sql.field.read(cx).text().is_empty()
                && session.history.entries().is_empty()
                && session.sql.preview_for_test().is_none()
                && page.postgres.picker.is_none()
        }));
    }
}
