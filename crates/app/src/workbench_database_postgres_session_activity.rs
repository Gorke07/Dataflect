//! Read-only sessions belonging to the connected login and database.

use super::*;
use crate::workbench::database_glue::{
    cells::cell_text,
    history::{history_detail, history_label},
    inspector::inspector_button,
    tabs::new_sql_tab_hint,
};

pub(super) struct Report {
    preview: Option<Preview>,
    refresh_failed: bool,
    scroll: gpui::ScrollHandle,
    refresh: FocusHandle,
    history: FocusHandle,
    pub(super) close: FocusHandle,
}

impl PostgresPreview {
    pub(in super::super) fn session_activity_open(&self) -> bool {
        self.session.as_ref().is_some_and(|session| session.activity.is_some())
    }
}

impl DatabasePage {
    pub(super) fn can_open_session_activity(&self, cx: &App) -> bool {
        self.postgres.session.as_ref().is_some_and(|session| session.endpoint.engine.supports_full_workspace() && session.activity.is_none())
            && cx.global::<Settings>().database_enabled
            && !self.postgres.running()
            && !self.postgres.navigation_blocked()
            && !self.postgres.comparison_open()
            && !self.choosing_file
    }

    pub(super) fn open_session_activity(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_open_session_activity(cx) {
            return;
        }
        self.dismiss_postgres_picker(window, cx);
        let Some(session) = self.postgres.session.as_mut() else { return };
        let close = cx.focus_handle();
        window.focus(&close);
        session.activity = Some(Report {
            preview: None,
            refresh_failed: false,
            scroll: gpui::ScrollHandle::new(),
            refresh: cx.focus_handle(),
            history: cx.focus_handle(),
            close,
        });
        self.refresh_session_activity(cx);
    }

    fn refresh_session_activity(&mut self, cx: &mut Context<Self>) {
        let Some(session) = self.postgres.session.as_ref().filter(|s| s.activity.is_some()) else { return };
        if self.postgres.work.as_ref().is_some_and(|work| !matches!(work.kind, WorkKind::ReadingSessionActivity)) || !cx.global::<Settings>().database_enabled {
            return;
        }
        let owner = session.connection_id();
        let (endpoint, password, ca) = (session.endpoint.clone(), session.password.clone(), session.ca.clone());
        let (id, cancellation) = self.postgres.start_work(WorkKind::ReadingSessionActivity);
        let read = cx.background_spawn(async move { driver::session_activity(&endpoint, &password, ca.as_deref(), &cancellation) });
        cx.spawn(async move |this, cx| {
            let result = read.await;
            this.update(cx, |page, cx| {
                if !page.postgres.finish_work(id) {
                    return;
                }
                let Some(report) = page.postgres.session.as_mut().filter(|s| s.connection_id() == owner).and_then(|s| s.activity.as_mut()) else { return };
                match result {
                    Ok(preview) => {
                        report.preview = Some(preview);
                        report.refresh_failed = false;
                    }
                    Err(error) => {
                        report.refresh_failed = true;
                        page.postgres.notice = Some(Notice::Failed(error));
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn choose_session_history_plan(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.postgres.session.as_ref() else { return };
        let Some(report) = session.activity.as_ref() else { return };
        if self.postgres.picker.is_some() || !cx.global::<Settings>().database_enabled {
            return;
        }
        let owner = session.connection_id();
        let entries = session.history.entries().to_vec();
        let focus = report.history.clone();
        let available = session.can_open_sql();
        let items = if available { entries.iter().map(|sql| pick_item(&history_label(sql), history_detail(sql))).collect() } else { Vec::new() };
        let message = if !available {
            new_sql_tab_hint(false)
        } else if entries.is_empty() {
            t("Run a query in this connection to plan it from history.").to_owned()
        } else {
            t("The selected query opens in a new SQL tab with its estimated plan.").to_owned()
        };
        let picker = cx.new(|cx| {
            Picker::new(vec![Source::List { prefix: "", items }], t("Choose a query from this connection’s history"), "", None, cx).with_message(message)
        });
        self.set_postgres_picker_with_focus(
            picker,
            Some(focus),
            move |page, _, pick, window, cx| {
                let Pick::Item { source: 0, index } = pick else { return };
                let Some(statement) = entries.get(index) else { return };
                if !cx.global::<Settings>().database_enabled
                    || !page.postgres.session.as_ref().is_some_and(|session| {
                        session.connection_id() == owner
                            && session.activity.is_some()
                            && session.can_open_sql()
                            && session.history.entries().contains(statement)
                    })
                {
                    return;
                }
                page.postgres.picker = None;
                page.close_session_activity(window, cx);
                page.open_remote_saved_query(statement, window, cx);
                page.execute_postgres_sql(SqlMode::Explain, window, cx);
            },
            window,
            cx,
        );
    }

    fn close_session_activity(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.postgres.session.as_mut() else { return };
        if session.activity.take().is_none() {
            return;
        }
        window.focus(&session.focus_handle(cx));
        if self.postgres.work.as_ref().is_some_and(|w| matches!(w.kind, WorkKind::ReadingSessionActivity)) {
            self.postgres.cancel_work();
        }
        self.postgres.notice = None;
        cx.notify();
    }
}

impl Report {
    pub(super) fn render(&self, p: &Palette, cx: &mut Context<DatabasePage>) -> gpui::AnyElement {
        let scroll = self.scroll.clone();
        let mut panel = div()
            .id("postgres-session-activity")
            .debug_selector(|| "postgres-session-activity".into())
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .gap(px(8.))
            .p(px(10.))
            .on_key_down(cx.listener(move |page, key: &gpui::KeyDownEvent, window, cx| {
                if key.keystroke.key == "escape" {
                    cx.stop_propagation();
                    page.close_session_activity(window, cx);
                    return;
                }
                let offset = scroll.offset();
                let end = -scroll.max_offset().height;
                let y = match key.keystroke.key.as_str() {
                    "up" => offset.y + px(24.),
                    "down" => offset.y - px(24.),
                    "pageup" => offset.y + scroll.bounds().size.height,
                    "pagedown" => offset.y - scroll.bounds().size.height,
                    "home" => px(0.),
                    "end" => end,
                    _ => return,
                };
                scroll.set_offset(gpui::point(offset.x, y.clamp(end, px(0.))));
                window.refresh();
                cx.stop_propagation();
            }))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(8.))
                    .child(div().flex_1().child(t("Session activity")))
                    .child(inspector_button("postgres-session-refresh", t("Refresh"), &self.refresh, false, p, cx, |page, _, cx| {
                        page.refresh_session_activity(cx)
                    }))
                    .child(inspector_button(
                        "postgres-session-history-plan",
                        t("Plan a query from my history…"),
                        &self.history,
                        false,
                        p,
                        cx,
                        |page, window, cx| page.choose_session_history_plan(window, cx),
                    ))
                    .child(inspector_button("postgres-session-close", t("Back"), &self.close, false, p, cx, |page, window, cx| {
                        page.close_session_activity(window, cx)
                    })),
            )
            .child(div().text_color(c(p.text_muted)).child(t("Other sessions for this login in the current database.")));
        if let Some(preview) = &self.preview {
            if self.refresh_failed {
                panel = panel.child(t("Showing the last successful snapshot."));
            }
            if preview.rows.is_empty() {
                let message = t("No other sessions for this login in the current database.");
                panel =
                    panel.child(div().relative().child(control(Control::live_status(t("Database Manager"), "postgres-session-empty", message))).child(message));
            } else {
                let mut headers = vec![t("Session ID"), t("State"), t("State age (s)"), t("Wait / stage")];
                if preview.columns.len() == 5 {
                    headers.push(t("Blocking sessions"));
                }
                panel = panel
                    .child(activity_row(headers.iter().map(|s| s.to_string()), p).font_weight(gpui::FontWeight::SEMIBOLD))
                    .child(div().id("postgres-activity-rows").track_scroll(&self.scroll).overflow_y_scroll().flex_1().min_h_0().children(
                        preview.rows.iter().enumerate().map(|(index, row)| {
                            let values: Vec<_> = row.iter().map(cell_text).collect();
                            let label = headers.iter().zip(&values).map(|(header, value)| format!("{header} {value}")).collect::<Vec<_>>().join(", ");
                            activity_row(values, p).relative().child(control(Control::text(
                                t("Database Manager"),
                                format!("postgres-activity-row-{index}"),
                                accesskit::Role::Row,
                                label,
                            )))
                        }),
                    ))
                    .when(preview.more_rows, |panel| panel.child(t("Showing the first 100 sessions.")));
            }
        }
        panel.into_any_element()
    }
}

fn activity_row(values: impl IntoIterator<Item = String>, p: &Palette) -> gpui::Div {
    div()
        .flex()
        .min_w_0()
        .gap(px(6.))
        .py(px(4.))
        .border_b_1()
        .border_color(c(p.border))
        .children(values.into_iter().map(|value| div().flex_1().min_w_0().child(value)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workbench::database_glue::tests::wait_for_off_thread_sql;

    #[gpui::test]
    fn native_session_activity_preserves_sql_and_retries_errors(cx: &mut gpui::TestAppContext) {
        let _english = crate::i18n::LangGuard::set("en");
        let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
        cx.simulate_resize(gpui::size(px(660.), px(780.)));
        workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
        let page = workbench.read_with(cx, |workbench, _| match workbench.tabs.page.clone() {
            Some(Page::Database(page)) => page,
            _ => panic!("Database Manager did not open"),
        });
        // A configured fixture additionally exercises a real companion handshake and database snapshot.
        let live = std::env::var("DATAFLECT_TEST_NATIVE_SESSION_ACTIVITY").ok();
        let engine = match std::env::var("DATAFLECT_TEST_NATIVE_SESSION_ENGINE").as_deref() {
            Ok("mysql" | "mariadb") => Engine::Mysql,
            _ => Engine::Postgres,
        };
        let endpoint = Endpoint::parse_for(engine, live.as_deref().unwrap_or("reader@127.0.0.1:1 fixture")).unwrap();
        let port = endpoint.port;
        let ca = live.as_ref().map(|_| read_ca(Path::new(&std::env::var("DATAFLECT_TEST_NATIVE_SESSION_CA").unwrap())).unwrap());
        let password = std::env::var("DATAFLECT_TEST_NATIVE_SESSION_PASSWORD").unwrap_or_default();
        let store_dir = tempfile::tempdir().unwrap();
        page.update_in(cx, |page, window, cx| {
            let catalog = driver::RemoteCatalog { relations: Vec::new(), more: false, timescale: Vec::new() };
            page.postgres.session = Some(workspace::Session::new(endpoint, ca, password, catalog, None, window, cx));
            page.open_remote_saved_query("SELECT 42", window, cx);
            let editor = &mut page.postgres.session.as_mut().unwrap().sql;
            editor.set_result(
                SqlMode::Run,
                Preview { columns: vec!["v".into()], rows: vec![vec![database::Cell::Integer(42)]], hidden_columns: 0, more_rows: false },
                "SELECT 42".into(),
                Vec::new(),
            );
            page.pick_postgres_profile(profiles::Store::open_for_test(store_dir.path()).unwrap(), Vec::new(), window, cx);
        });
        cx.run_until_parked();
        cx.simulate_input("Session activity");
        cx.simulate_keystrokes("enter");
        wait_for_off_thread_sql(cx, |cx| page.read_with(cx, |page, _| page.postgres.session_activity_open() && !page.postgres.running()));
        page.update_in(cx, |page, _, _| {
            let session = page.postgres.session.as_mut().unwrap();
            let report = session.activity.as_mut().unwrap();
            if live.is_some() {
                let snapshot = report.preview.as_ref().expect("live session report");
                let mut expected_headers = vec!["Session ID", "State", "State age (s)", "Wait / stage"];
                if engine == Engine::Postgres {
                    expected_headers.push("Blocking sessions");
                }
                assert_eq!(snapshot.columns, expected_headers);
                if let Ok(count) = std::env::var("DATAFLECT_TEST_NATIVE_SESSION_COUNT") {
                    assert_eq!(snapshot.rows.len(), count.parse::<usize>().unwrap());
                }
                if let Ok(lock) = std::env::var("DATAFLECT_TEST_NATIVE_SESSION_LOCK") {
                    let (waiter, holder) = lock.split_once(':').unwrap();
                    let row = snapshot.rows.iter().find(|row| cell_text(&row[0]) == waiter).expect("blocked session");
                    assert!(cell_text(&row[3]).contains("Lock"));
                    if holder == "hidden" {
                        assert_eq!(row[4], Cell::Null);
                    } else {
                        assert_eq!(cell_text(&row[4]), holder);
                    }
                }
            } else {
                assert!(report.refresh_failed && report.preview.is_none());
                report.preview = Some(Preview {
                    columns: vec!["Session ID".into(), "State".into(), "State age (s)".into(), "Wait / stage".into()],
                    rows: Vec::new(),
                    more_rows: false,
                    hidden_columns: 0,
                });
            }
            session.endpoint.port = 1;
        });
        cx.run_until_parked();
        let previous = page.read_with(cx, |page, _| page.postgres.session.as_ref().unwrap().activity.as_ref().unwrap().preview.clone());
        let refresh = cx.debug_bounds("postgres-session-refresh").expect("session refresh");
        cx.simulate_click(refresh.center(), gpui::Modifiers::none());
        wait_for_off_thread_sql(cx, |cx| page.read_with(cx, |page, _| !page.postgres.running()));
        page.read_with(cx, |page, _| {
            let report = page.postgres.session.as_ref().unwrap().activity.as_ref().unwrap();
            assert!(report.refresh_failed);
            assert_eq!(report.preview, previous);
        });
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        page.read_with(cx, |page, cx| {
            let session = page.postgres.session.as_ref().unwrap();
            assert!(session.activity.is_none());
            assert!(session.sql_active());
            assert_eq!(session.sql.field.read(cx).text(), "SELECT 42");
            assert_eq!(session.sql.preview_for_test().unwrap().1.rows, [vec![database::Cell::Integer(42)]]);
        });

        let old_editor = page.update_in(cx, |page, window, cx| {
            let session = page.postgres.session.as_mut().unwrap();
            session.endpoint.port = port;
            let old_editor = session.sql.field.entity_id();
            if live.is_some() {
                page.open_remote_saved_query("SELECT 73 AS from_history", window, cx);
                page.execute_postgres_sql(SqlMode::Run, window, cx);
            } else {
                session.history.record("SELECT 73 AS from_history");
            }
            old_editor
        });
        wait_for_off_thread_sql(cx, |cx| page.read_with(cx, |page, _| !page.postgres.running()));
        page.update_in(cx, |page, window, cx| page.open_session_activity(window, cx));
        wait_for_off_thread_sql(cx, |cx| page.read_with(cx, |page, _| !page.postgres.running()));
        let click_plan = |cx: &mut gpui::VisualTestContext| {
            let bounds = cx.debug_bounds("postgres-session-history-plan").expect("history plan button");
            cx.simulate_click(bounds.center(), gpui::Modifiers::none());
            cx.run_until_parked();
        };
        click_plan(cx);
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert!(page.read_with(cx, |page, _| page.postgres.session_activity_open() && page.postgres.picker.is_none()));
        click_plan(cx);
        cx.simulate_input("from_history");
        cx.simulate_keystrokes("enter");
        wait_for_off_thread_sql(cx, |cx| page.read_with(cx, |page, _| !page.postgres.session_activity_open() && !page.postgres.running()));
        page.update(cx, |page, cx| {
            let session = page.postgres.session.as_mut().unwrap();
            assert_eq!(session.sql.field.read(cx).text(), "SELECT 73 AS from_history");
            if live.is_some() {
                let (mode, plan) = session.sql.preview_for_test().expect("live estimated plan");
                assert!(mode == SqlMode::Explain && !plan.rows.is_empty());
            }
            let previous = session.sql_editor_mut(old_editor).expect("original SQL document");
            assert_eq!(previous.field.read(cx).text(), "SELECT 42");
            assert_eq!(previous.preview_for_test().unwrap().1.rows, [vec![database::Cell::Integer(42)]]);
        });
    }
}
