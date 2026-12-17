//! Database Manager controls and SQLite catalog rendering.

use database::RelationKind;

use super::*;

impl DatabasePage {
    pub(super) fn cancel_from_toolbar(&mut self, action: ToolbarAction, window: &mut Window, cx: &mut Context<Self>) {
        let focused = self.toolbar_focus[action as usize].is_focused(window);
        let focus = match action {
            ToolbarAction::CancelServerQuery => {
                self.cancel_postgres_query(cx);
                if focused { self.postgres_query_cancel_focus(cx) } else { None }
            }
            ToolbarAction::Cancel => {
                self.cancel_operation(cx);
                if focused && self.query_cancel.is_some() { self.active_sql().map(|field| field.focus_handle(cx)) } else { None }
            }
            _ => return,
        };
        if let Some(focus) = focus {
            window.focus(&focus);
        }
    }

    fn move_cursor(&mut self, delta: isize, cx: &mut Context<Self>) {
        self.cursor = self.cursor.saturating_add_signed(delta).min(self.matches.len().saturating_sub(1));
        self.catalog_scroll.scroll_to_item(self.cursor, if delta < 0 { ScrollStrategy::Top } else { ScrollStrategy::Bottom });
        cx.notify();
    }

    pub(super) fn database_picker_layer(&self, picker: Option<&Entity<Picker>>, window: &Window, cx: &App) -> Option<AnyElement> {
        let picker = picker?;
        if Some(picker.entity_id()) == self.column_filter_picker {
            return None;
        }
        let action_menu = picker.read(cx).is_action_menu();
        let width = window.viewport_size().width;
        let popup_width = (width - px(16.)).min(px(if action_menu { 320. } else { 420. })).max(px(0.));
        let position = if let Some((_, position)) = self.action_menu_position.filter(|(id, _)| *id == picker.entity_id()) {
            Some(position)
        } else if action_menu {
            self.connection_menu_anchor.get().map(|anchor| gpui::point(anchor.right() + px(5.), anchor.top()))
        } else {
            None
        };
        let position = position.unwrap_or_else(|| gpui::point((width - popup_width) / 2., window.viewport_size().height / 5.));
        let dismiss = |picker: &Entity<Picker>| {
            let picker = picker.clone();
            move |_: &gpui::MouseDownEvent, _: &mut Window, cx: &mut App| {
                picker.update(cx, |_, cx| cx.emit(PickerEvent::Dismiss));
                cx.stop_propagation();
            }
        };
        Some(
            gpui::deferred(
                div()
                    .id("database-picker-backdrop")
                    .absolute()
                    .inset_0()
                    .occlude()
                    .on_mouse_down(MouseButton::Left, dismiss(picker))
                    .on_mouse_down(MouseButton::Right, dismiss(picker))
                    .child(
                        gpui::anchored().position(position).snap_to_window().child(
                            div()
                                .id("database-picker-popup")
                                .debug_selector(|| "database-picker-popup".into())
                                .w(popup_width)
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
                                .child(picker.clone()),
                        ),
                    ),
            )
            .into_any_element(),
        )
    }

    /// Whether a toolbar command is unavailable now. Keyboard shortcuts check the same rule as the buttons.
    pub(super) fn toolbar_disabled(&self, action: ToolbarAction, cx: &App) -> bool {
        match action {
            ToolbarAction::OpenObject => !self.can_pick_database_object(cx),
            ToolbarAction::NewConnectionForm => !self.can_open_database_connection_form(cx),
            ToolbarAction::ToggleCatalog => false,
            ToolbarAction::SqlActions | ToolbarAction::DataActions => self.sqlite_actions(action, cx).is_empty(),
            ToolbarAction::Open => {
                self.busy
                    || self.choosing_file
                    || self.postgres.navigation_blocked()
                    || self.sqlite_edit_navigation_blocked()
                    || self.sqlite_import_blocks_navigation()
            }
            ToolbarAction::ProbePostgres => {
                self.choosing_file
                    || self.query_cancel.is_some()
                    || self.sqlite_recovery_work.is_some()
                    || self.sqlite_edit_navigation_blocked()
                    || self.sqlite_import_blocks_navigation()
                    || !self.postgres.can_cancel() && (self.postgres.running() || self.postgres.navigation_blocked())
            }
            ToolbarAction::SavePostgres => !self.postgres.can_save(),
            ToolbarAction::DisconnectPostgres => !self.postgres.connected() || self.postgres.navigation_blocked(),
            ToolbarAction::Structure => !self.can_toggle_sqlite_structure(cx),
            ToolbarAction::EditData => self.busy || self.choosing_file || self.saved_query_picker_open() || self.sqlite_edit_target().is_none(),
            ToolbarAction::RefreshData => self.busy || self.choosing_file || self.tabs.active().is_none_or(|tab| self.sqlite_edit_tab_blocked(tab.id)),
            ToolbarAction::RefreshSchema => !self.can_refresh_database_schema(cx),
            ToolbarAction::CopyDefinition => self.active_definition().is_none(),
            ToolbarAction::ExportRemote => !self.can_export_postgres(cx),
            ToolbarAction::ImportRemote => !self.can_start_postgres_import(cx),
            ToolbarAction::TransferSqlite => !self.can_start_sqlite_transfer(cx),
            ToolbarAction::ImportLocal => !self.can_start_sqlite_import(cx),
            ToolbarAction::CheckSql => {
                !self.sqlite_sql_available(cx) || self.catalog.is_none() || self.active_sql().is_none_or(|field| field.read(cx).text().trim().is_empty())
            }
            ToolbarAction::CancelServerQuery => !self.postgres.can_cancel(),
            ToolbarAction::CompareData => !self.can_compare_remote_data(cx),
            ToolbarAction::DesignTable => !self.can_design_table(cx),
            ToolbarAction::SchemaDiagram => !self.can_open_schema_diagram(cx),
            ToolbarAction::AnalyzeResult => !self.can_analyze_results(cx),
            ToolbarAction::Notebook => !self.can_open_notebook(cx),
            ToolbarAction::Cancel => self.active_cancellation().is_none_or(QueryCancellation::is_cancelled),
            ToolbarAction::CopyCsv => self.tabs.active().is_none_or(|tab| tab.state.displayed_output().is_none()),
            ToolbarAction::Inspect | ToolbarAction::InspectRow => {
                self.tabs.active().and_then(|tab| tab.state.displayed_output()).is_none_or(|out| out.snapshot.preview.rows.is_empty())
            }
            ToolbarAction::SavedQueries => self.saved_query_owner(cx).is_none() || self.saved_query_picker_open(),
            ToolbarAction::CompareSchemas => {
                !self.postgres.connected()
                    || self.postgres.client_identity_active()
                    || self.busy
                    || self.choosing_file
                    || self.postgres.running()
                    || self.saved_query_picker_open()
            }
            ToolbarAction::SwitchOutput => false,
            _ => {
                self.busy
                    || self.choosing_file
                    || match action {
                        ToolbarAction::Previous | ToolbarAction::Next | ToolbarAction::Filter | ToolbarAction::Sort | ToolbarAction::ClearFilter
                            if self.tabs.active().is_some_and(|tab| self.sqlite_edit_tab_blocked(tab.id)) =>
                        {
                            true
                        }
                        ToolbarAction::Run | ToolbarAction::Explain | ToolbarAction::Format => {
                            self.active_sql().is_none_or(|field| field.read(cx).text().trim().is_empty())
                        }
                        ToolbarAction::RunScript => {
                            self.inline_picker.is_some() || self.active_sql().is_none_or(|field| field.read(cx).text().trim().is_empty())
                        }
                        ToolbarAction::History => self.history.entries().is_empty() || !self.tabs.can_open_sql(),
                        ToolbarAction::CopyHistory => self.history.entries().is_empty(),
                        ToolbarAction::Export => self.export_intent().is_none(),
                        ToolbarAction::Previous => self.tabs.active().is_none_or(|tab| tab.state.browse.page == 0),
                        ToolbarAction::Next => self.tabs.active().is_none_or(|tab| !Self::can_advance(&tab.state)),
                        ToolbarAction::SearchRows => {
                            self.inline_picker.is_some() || self.tabs.active().is_none_or(|tab| self.ready_sqlite_browse(tab.id, cx).is_none())
                        }
                        ToolbarAction::VisibleColumns => {
                            self.inline_picker.is_some()
                                || self.tabs.active().and_then(|tab| self.ready_sqlite_browse(tab.id, cx)).is_none_or(|(_, preview)| preview.columns.len() < 2)
                        }
                        ToolbarAction::BuildSelect => {
                            self.inline_picker.is_some()
                                || !self.tabs.can_open_sql()
                                || self.tabs.active().and_then(|tab| self.ready_sqlite_browse(tab.id, cx)).is_none_or(|(_, preview)| preview.columns.is_empty())
                        }
                        ToolbarAction::Filter | ToolbarAction::Sort => {
                            self.tabs.active().is_none_or(|tab| tab.state.output.as_ref().is_none_or(|out| out.snapshot.preview.columns.is_empty()))
                        }
                        _ => false,
                    }
            }
        }
    }

    pub(super) fn button(&self, action: ToolbarAction, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let action = if matches!(action, ToolbarAction::ProbePostgres) && self.postgres.running_sql() { ToolbarAction::CancelServerQuery } else { action };
        let (id, label) = match action {
            ToolbarAction::Open => ("sqlite-open", t("Open local SQLite…")),
            ToolbarAction::NewConnectionForm => ("database-new-connection", t("New Connection…")),
            ToolbarAction::OpenObject => ("database-open-object", t("Open database object…")),
            ToolbarAction::ToggleCatalog => ("database-toggle-catalog", t("Tables and views")),
            ToolbarAction::ProbePostgres if self.postgres.exporting() => ("postgres-cancel-export", t("Cancel export")),
            ToolbarAction::CancelServerQuery => ("postgres-cancel-probe", t("Cancel query")),
            ToolbarAction::ProbePostgres if self.postgres.can_cancel() => ("postgres-cancel-probe", t("Cancel database operation")),
            ToolbarAction::ProbePostgres => ("postgres-probe", t("Database connections…")),
            ToolbarAction::SavePostgres => ("postgres-save-profile", t("Save connection…")),
            ToolbarAction::DisconnectPostgres => ("postgres-disconnect", t("Disconnect")),
            ToolbarAction::Run => ("sqlite-run", sql_scope::run_label(self.active_sql().map(|field| field.read(cx)))),
            ToolbarAction::SqlActions => ("sqlite-sql-actions-menu", t("SQL actions…")),
            ToolbarAction::DataActions => ("sqlite-data-actions", t("Data actions…")),
            ToolbarAction::RunScript => ("sqlite-run-script", t("Run script")),
            ToolbarAction::Explain => ("sqlite-explain", sql_scope::explain_label(self.active_sql().map(|field| field.read(cx)))),
            ToolbarAction::Format => ("sqlite-format", t("Format SQL")),
            ToolbarAction::CheckSql => ("sqlite-check-sql", t("Check SQL")),
            ToolbarAction::History => ("sqlite-history", t("SQL history…")),
            ToolbarAction::CopyHistory => ("sqlite-copy-history", t("Copy from SQL history…")),
            ToolbarAction::SavedQueries => ("database-saved-queries", t("Saved queries…")),
            ToolbarAction::CompareSchemas if self.can_compare_remote_data(cx) => ("database-compare-schemas", t("Compare…")),
            ToolbarAction::CompareSchemas => ("database-compare-schemas", t("Compare schemas…")),
            ToolbarAction::CompareData => ("postgres-compare-data", t("Compare data…")),
            ToolbarAction::SwitchOutput => {
                ("sqlite-switch-output", if self.tabs.active().is_some_and(|tab| tab.state.showing_plan) { t("Show results") } else { t("Show query plan") })
            }
            ToolbarAction::Previous => ("sqlite-page-previous", t("Previous page")),
            ToolbarAction::Next => ("sqlite-page-next", t("Next page")),
            ToolbarAction::SearchRows => ("sqlite-browse-search", t("Search rows…")),
            ToolbarAction::VisibleColumns => ("sqlite-browse-columns", t("Columns…")),
            ToolbarAction::BuildSelect => ("sqlite-browse-build-select", t("Open as SQL…")),
            ToolbarAction::DesignTable => ("database-design-table", t("Design table…")),
            ToolbarAction::SchemaDiagram => ("database-schema-diagram", t("Schema ER diagram")),
            ToolbarAction::AnalyzeResult => ("database-analyze-result", t("Analyze results…")),
            ToolbarAction::Notebook => ("database-notebook", t("SQL notebook")),
            ToolbarAction::Filter => ("sqlite-browse-filter", t("Filter…")),
            ToolbarAction::EditData => ("sqlite-edit-data", t("Edit data")),
            ToolbarAction::RefreshData => ("sqlite-browse-refresh", t("Refresh data")),
            ToolbarAction::RefreshSchema if self.postgres.connected() => ("postgres-refresh-schema", t("Refresh schema")),
            ToolbarAction::RefreshSchema => ("sqlite-refresh-schema", t("Refresh schema")),
            ToolbarAction::Structure if self.structure_visible() => ("sqlite-show-data", t("Show data")),
            ToolbarAction::Structure => ("sqlite-show-structure", t("Structure")),
            ToolbarAction::CopyDefinition => ("sqlite-copy-definition", t("Copy definition")),
            ToolbarAction::ClearFilter => ("sqlite-clear-filter", t("Clear all filters")),
            ToolbarAction::Sort => ("sqlite-browse-sort", t("Sort…")),
            ToolbarAction::CopyCsv => ("sqlite-copy-preview", t("Copy shown rows as CSV")),
            ToolbarAction::Inspect => ("sqlite-inspect", t("Inspect cell")),
            ToolbarAction::InspectRow => ("sqlite-inspect-row", t("Inspect row")),
            ToolbarAction::Export => ("sqlite-export", t("Export…")),
            ToolbarAction::ExportRemote => ("postgres-export", t("Export…")),
            ToolbarAction::ImportRemote => ("postgres-import", t("Import…")),
            ToolbarAction::TransferSqlite => ("postgres-transfer-sqlite", t("Transfer from SQLite…")),
            ToolbarAction::ImportLocal => ("sqlite-import", t("Import…")),
            ToolbarAction::Cancel if self.sqlite_import_work.is_some() => ("sqlite-cancel-import", t("Cancel import")),
            ToolbarAction::Cancel => (
                if self.export_cancel.is_some() { "sqlite-cancel-export" } else { "sqlite-cancel-query" },
                if self.export_cancel.is_some() {
                    t("Cancel export")
                } else if self.sqlite_recovery_work.is_some() {
                    t("Cancel recovery operation")
                } else {
                    t("Cancel query")
                },
            ),
        };
        let focus = &self.toolbar_focus[action as usize];
        let disabled = self.toolbar_disabled(action, cx);
        let connection_menu = id == "postgres-probe";
        let menu_open = connection_menu
            && self
                .postgres
                .active_picker()
                .is_some_and(|picker| self.action_menu_position.is_none_or(|(id, _)| id != picker.entity_id()) && picker.read(cx).is_action_menu());
        let mut semantic = Control::new(t("Database Manager"), id, accesskit::Role::Button, label).focus(focus.clone());
        if matches!(action, ToolbarAction::SqlActions | ToolbarAction::DataActions) {
            semantic = semantic.expanded(self.inline_picker.as_ref().is_some_and(|state| state.picker.read(cx).is_action_menu()));
        }
        if connection_menu {
            semantic = semantic.expanded(menu_open);
        }
        if matches!(action, ToolbarAction::ToggleCatalog) {
            semantic = semantic.expanded(self.catalog_visible()).description(if self.catalog_visible() {
                t("Hide tables and views")
            } else {
                t("Show tables and views")
            });
        }
        semantic.disabled = disabled;
        if !disabled {
            semantic = semantic.on_entity(cx.entity().downgrade(), move |page, window, cx| action.activate(page, window, cx));
        }
        let row_inspector_open = self.tabs.active().and_then(|tab| tab.state.displayed_output()).is_some_and(|output| output.row_inspector.is_some());
        if matches!(action, ToolbarAction::InspectRow) {
            semantic = semantic.expanded(row_inspector_open);
        }
        let icon = match action {
            ToolbarAction::NewConnectionForm => Some("plus"),
            ToolbarAction::ToggleCatalog => Some("panel-left"),
            ToolbarAction::DesignTable => Some("table"),
            ToolbarAction::Export | ToolbarAction::ExportRemote => Some("cloud-download"),
            ToolbarAction::AnalyzeResult => Some("gauge"),
            ToolbarAction::Inspect => Some("eye"),
            ToolbarAction::InspectRow => Some("panel-right"),
            ToolbarAction::Run => Some("play"),
            ToolbarAction::RunScript => Some("file-text"),
            ToolbarAction::CheckSql => Some("circle-check"),
            ToolbarAction::Explain => Some("list-tree"),
            ToolbarAction::SqlActions | ToolbarAction::DataActions => Some("ellipsis"),
            ToolbarAction::CancelServerQuery | ToolbarAction::Cancel if self.query_cancel.is_some() || self.postgres.running_sql() => Some("square"),
            ToolbarAction::Notebook => Some("book-open"),
            ToolbarAction::SchemaDiagram => Some("list-tree"),
            ToolbarAction::Open if self.catalog.is_some() || self.postgres.connected() => Some("folder-open"),
            ToolbarAction::OpenObject => Some("search"),
            ToolbarAction::SavedQueries if self.catalog.is_some() && !self.postgres.connected() => Some("bookmark"),
            ToolbarAction::Previous => Some("arrow-left"),
            ToolbarAction::Next => Some("arrow-right"),
            ToolbarAction::RefreshData | ToolbarAction::RefreshSchema => Some("refresh-cw"),
            ToolbarAction::Filter => Some("list-filter"),
            ToolbarAction::SearchRows => Some("search"),
            ToolbarAction::Sort => Some("arrow-down"),
            ToolbarAction::VisibleColumns => Some("sliders"),
            ToolbarAction::EditData => Some("pencil"),
            ToolbarAction::Structure => Some("list-tree"),
            ToolbarAction::CopyCsv => Some("copy"),
            _ => None,
        };
        let icon = if connection_menu { Some("ellipsis") } else { icon };
        let object_finder = matches!(action, ToolbarAction::OpenObject);
        let show_finder_label = object_finder && self.workspace_width.get().is_none_or(|width| width >= FINDER_LABEL_MIN_WIDTH);
        let show_connection_label = matches!(action, ToolbarAction::NewConnectionForm) && self.catalog.is_none() && !self.postgres.connected();
        let icon_only = icon.is_some() && !show_connection_label && !show_finder_label;
        let primary = matches!(action, ToolbarAction::Run)
            && !disabled
            && self.tabs.active().and_then(|tab| tab.state.sql.as_ref()).is_none_or(|sql| sql.parameters.is_none());
        let foreground = if disabled {
            p.text_muted
        } else if primary {
            p.on_accent
        } else {
            p.text
        };
        div()
            .id(id)
            .debug_selector(move || id.into())
            .relative()
            .track_focus(&focus.clone().tab_stop(!disabled))
            .border_1()
            .border_color(gpui::transparent_black())
            .when(object_finder || matches!(action, ToolbarAction::ToggleCatalog), |element| element.border_color(c(p.border)))
            .focus(|element| element.border_color(c(if primary { p.on_accent } else { p.accent })))
            .rounded(px(theme::radius::SM))
            .when_else(icon_only, |element| element.w(px(26.)), |element| element.px(px(8.)))
            .h(px(26.))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .gap(px(4.))
            .text_color(c(foreground))
            .when(matches!(action, ToolbarAction::InspectRow) && row_inspector_open, |button| button.bg(c(p.surface_active)))
            .when(primary, |element| element.bg(c(p.accent)).font_weight(gpui::FontWeight::SEMIBOLD))
            .child(control(semantic))
            .when(connection_menu, |button| {
                let anchor = self.connection_menu_anchor.clone();
                let page = cx.entity().downgrade();
                button.child(
                    gpui::canvas(
                        move |bounds, _, cx| {
                            if anchor.replace(Some(bounds)) != Some(bounds) && menu_open {
                                cx.defer(move |cx| {
                                    page.update(cx, |_, cx| cx.notify()).ok();
                                });
                            }
                        },
                        |_, (), _, _| {},
                    )
                    .absolute()
                    .size_full(),
                )
            })
            .children(icon.map(|name| ui::icon(name, 14., foreground)))
            .when_else(icon_only, |element| element.tooltip(move |_, cx| cx.new(|_| Tooltip(label.into())).into()), |element| element.child(label))
            .when(!disabled, |element| {
                element
                    .key_context("DatabaseToolbar")
                    .cursor_pointer()
                    .hover(|element| if primary { element.border_color(c(p.on_accent)) } else { element.bg(c(p.surface_hover)) })
                    .when(matches!(action, ToolbarAction::Run | ToolbarAction::Explain | ToolbarAction::CheckSql), |element| {
                        // Keep the editor's caret and selection until the click captures the statement.
                        element.block_mouse_except_scroll().on_mouse_down(gpui::MouseButton::Left, |_, window, _| window.prevent_default())
                    })
                    .on_click(cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                        // The toolbar binding handles the key press. GPUI also sends a click on key release.
                        if !event.is_keyboard() && (!matches!(action, ToolbarAction::ProbePostgres) || event.click_count() < 2) {
                            action.activate(this, window, cx);
                        }
                    }))
                    .on_action(cx.listener(move |this, _: &ActivateDatabaseToolbarControl, window, cx| action.activate(this, window, cx)))
            })
    }

    pub(super) fn relation_row(&self, position: usize, focused: bool, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        // A list frame can outlive the catalog or match list it was laid out for (a reload or a refilter in between),
        // so a stale position renders an empty row instead of panicking.
        let Some((index, relation)) = self.matches.get(position).and_then(|&index| Some((index, self.catalog.as_ref()?.relations.get(index)?))) else {
            return div().h(px(ROW_HEIGHT)).into_any_element();
        };
        let kind = match relation.kind {
            RelationKind::Table => t("Table"),
            RelationKind::View => t("View"),
        };
        let tooltip = relation.name.clone();
        let data_id = self.tabs.data_id(relation);
        let selected = data_id.is_some_and(|id| self.tabs.active().is_some_and(|tab| tab.id == id));
        let mut semantic = Control::new(t("Database Manager"), format!("relation-{index}"), accesskit::Role::Button, relation.name.clone())
            .description(kind)
            .selected(selected);
        let revision = self.catalog_revision;
        let available = (!self.busy || data_id.is_some()) && !self.choosing_file && !self.sqlite_schema_refresh;
        semantic.disabled = !available;
        if available {
            semantic = semantic.on_entity(cx.entity().downgrade(), move |this, window, cx| {
                if this.catalog_revision == revision {
                    this.open_relation(index, window, cx);
                }
            });
        }
        div()
            .id(("sqlite-relation", index))
            .debug_selector(move || format!("sqlite-relation-{index}"))
            .relative()
            .w_full()
            .h(px(ROW_HEIGHT))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(6.))
            .pl(px(27.))
            .pr(px(8.))
            .border_l_2()
            .border_color(c(if focused && self.cursor == position { p.accent } else { p.bg }))
            .when(selected, |element| element.bg(c(p.surface_active)))
            .when(available, |element| {
                element.cursor_pointer().hover(|element| element.bg(c(p.surface_hover))).on_click(cx.listener(move |this, _, window, cx| {
                    if this.catalog_revision == revision {
                        window.focus(&this.catalog_focus);
                        this.open_relation(index, window, cx);
                    }
                }))
            })
            .child(control(semantic))
            .child(ui::icon(if relation.kind == RelationKind::Table { "table" } else { "list" }, 13., if selected { p.accent } else { p.text_muted }))
            .tooltip(move |_, cx| cx.new(|_| Tooltip(tooltip.clone().into())).into())
            .child(div().flex_1().min_w_0().truncate().child(relation.name.clone()))
            .into_any_element()
    }

    fn toggle_sqlite_schema(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sidebar.sqlite_collapsed = !self.sidebar.sqlite_collapsed;
        window.focus(&self.catalog_focus);
        if !self.sidebar.sqlite_collapsed {
            self.catalog_scroll.scroll_to_item(self.cursor, ScrollStrategy::Center);
        }
        cx.notify();
    }

    pub(super) fn relation_list(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let count = self.matches.len();
        let collapsed = self.sidebar.sqlite_collapsed;
        // SQLite's primary schema identifier is also used to qualify names in SQL.
        let schema = "main";
        let disclosure = Control::new(t("Database Manager"), "sqlite-schema-main", accesskit::Role::Button, schema)
            .expanded(!collapsed)
            .on_entity(cx.entity().downgrade(), Self::toggle_sqlite_schema);
        let palette = *p;
        div()
            .id("sqlite-catalog")
            .debug_selector(|| "sqlite-catalog".into())
            .flex()
            .flex_col()
            .min_h_0()
            .border_color(c(p.border))
            .relative()
            .h_full()
            .w(self.catalog_width())
            .child(self.sidebar_size_probe(cx))
            .flex_none()
            .bg(c(p.surface))
            .child(self.database_connection_tree(p, cx))
            .child(self.sidebar_handle(sidebar::Axis::Height, p, cx))
            .child(catalog_heading("sqlite-catalog-heading", t("Tables and views"), p))
            .child(
                div()
                    .relative()
                    .flex_none()
                    .p(px(6.))
                    .child(control(
                        Control::new(t("Database Manager"), "sqlite-filter", accesskit::Role::SearchInput, t("Find tables and views"))
                            .focus(self.filter.focus_handle(cx))
                            .value(self.filter.read(cx).text()),
                    ))
                    .child(self.filter.clone()),
            )
            .when(self.catalog.as_ref().is_some_and(|catalog| catalog.more_relations), |panel| {
                panel.child(div().px(px(8.)).text_color(c(p.text_muted)).child(t("Showing the first 1,000 tables and views.")))
            })
            .when_else(
                count == 0,
                |element| element.child(catalog_empty("sqlite-catalog-empty", self.filter.read(cx).text(), p)),
                |element| {
                    element.child(
                        catalog_rows()
                            .track_focus(&self.catalog_focus.clone().tab_stop(true))
                            .child(
                                div()
                                    .id("sqlite-schema-main")
                                    .debug_selector(|| "sqlite-schema-main".into())
                                    .relative()
                                    .flex()
                                    .flex_none()
                                    .items_center()
                                    .h(px(ROW_HEIGHT))
                                    .px(px(8.))
                                    .gap(px(5.))
                                    .cursor_pointer()
                                    .hover(|row| row.bg(c(p.surface_hover)))
                                    .when(collapsed, |row| row.bg(c(p.surface_active)))
                                    .child(control(disclosure))
                                    .child(icon(if collapsed { "chevron-right" } else { "chevron-down" }, 13., p.text_muted))
                                    .child(icon("database", 13., p.text_muted))
                                    .child(div().flex_1().font_weight(gpui::FontWeight::SEMIBOLD).child(schema))
                                    .child(div().text_color(c(p.text_muted)).text_size(px(text::XS.0)).child(count.to_string()))
                                    .on_click(cx.listener(|page, _, window, cx| page.toggle_sqlite_schema(window, cx))),
                            )
                            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                                match event.keystroke.key.as_str() {
                                    "left" if !this.sidebar.sqlite_collapsed => this.toggle_sqlite_schema(window, cx),
                                    "right" | "down" | "enter" | "space" if this.sidebar.sqlite_collapsed => this.toggle_sqlite_schema(window, cx),
                                    "up" if this.sidebar.sqlite_collapsed => return,
                                    "up" => this.move_cursor(-1, cx),
                                    "down" => this.move_cursor(1, cx),
                                    "enter" | "space" => this.open_current_relation(window, cx),
                                    _ => return,
                                }
                                cx.stop_propagation();
                            }))
                            .when(!collapsed, |tree| {
                                tree.child(
                                    uniform_list(
                                        "sqlite-catalog-rows",
                                        count,
                                        cx.processor(move |this, range: std::ops::Range<usize>, window, cx| {
                                            let focused = this.catalog_focus.is_focused(window);
                                            range.map(|index| this.relation_row(index, focused, &palette, cx)).collect::<Vec<_>>()
                                        }),
                                    )
                                    .track_scroll(self.catalog_scroll.clone())
                                    .flex_1()
                                    .min_h_0(),
                                )
                            }),
                    )
                },
            )
    }
}

pub(super) fn catalog_heading(id: &'static str, label: &'static str, p: &Palette) -> gpui::Div {
    div()
        .relative()
        .flex_none()
        .px(px(10.))
        .pt(px(7.))
        .pb(px(4.))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_size(px(text::XS.0))
        .text_color(c(p.text_muted))
        .child(control(Control::text(t("Database Manager"), id, accesskit::Role::Heading, label)))
        .child(label)
}

pub(super) fn catalog_rows() -> gpui::Div {
    div().flex().flex_col().min_h_0().flex_1()
}

pub(super) fn catalog_empty(key: &'static str, search: &str, p: &Palette) -> impl IntoElement {
    let label = if search.trim().is_empty() { t("No tables or views") } else { t("No matching tables or views") };
    div()
        .id(key)
        .debug_selector(move || key.into())
        .relative()
        .min_h(px(ROW_HEIGHT))
        .flex()
        .flex_none()
        .items_center()
        .px(px(10.))
        .text_color(c(p.text_muted))
        .child(control(Control::text(t("Database Manager"), key, accesskit::Role::Status, label)))
        .child(label)
}

impl DatabasePage {
    fn sqlite_actions(&self, menu: ToolbarAction, cx: &App) -> Vec<(ToolbarAction, &'static str)> {
        use ToolbarAction::*;
        let actions: &[_] = match menu {
            SqlActions => &[(Format, t("Format SQL")), (History, t("SQL history…")), (CopyHistory, t("Copy from SQL history…"))],
            DataActions => &[(ImportLocal, t("Import…")), (BuildSelect, t("Open as SQL…"))],
            _ => return Vec::new(),
        };
        actions.iter().copied().filter(|(action, _)| !self.toolbar_disabled(*action, cx)).collect()
    }

    pub(super) fn sqlite_action_menu(&mut self, menu: ToolbarAction, at: Option<gpui::Point<gpui::Pixels>>, window: &mut Window, cx: &mut Context<Self>) {
        if self.saved_query_picker_open() || self.postgres.connected() {
            return;
        }
        let Some(tab) = self.tabs.active().map(|tab| tab.id) else { return };
        let revision = self.catalog_revision;
        let actions = self.sqlite_actions(menu, cx);
        if actions.is_empty() {
            return;
        }
        let (key, title) = match menu {
            ToolbarAction::SqlActions => ("sqlite-sql-actions-menu", t("SQL actions…")),
            ToolbarAction::DataActions => ("sqlite-data-actions", t("Data actions…")),
            _ => return,
        };
        let position = at.or_else(|| crate::a11y_controls::bounds_of(cx, window, "Database Manager", key).map(|bounds| bounds.bottom_left()));
        let items = actions.iter().map(|(_, label)| PickItem { label: (*label).into(), detail: None, keys: None }).collect();
        let picker = cx.new(|cx| Picker::new(vec![Source::List { prefix: "", items }], title, "", None, cx).with_action_menu([actions.len(), 0, 0, 0]));
        self.action_menu_position = position.map(|point| (picker.entity_id(), point));
        let subscription = cx.subscribe_in(&picker, window, move |page, picker, event: &PickerEvent, window, cx| {
            if page.inline_picker.as_ref().is_none_or(|active| &active.picker != picker) {
                return;
            }
            let selected = match event {
                PickerEvent::Confirm(Pick::Item { index, .. }) => actions.get(*index),
                PickerEvent::Dismiss => None,
                _ => return,
            };
            page.inline_picker = None;
            page.action_menu_position = None;
            window.focus(&page.toolbar_focus[menu as usize]);
            if let Some(&(action, _)) = selected
                && !page.postgres.connected()
                && revision == page.catalog_revision
                && page.tabs.active().is_some_and(|active| active.id == tab)
                && !page.toolbar_disabled(action, cx)
            {
                action.activate(page, window, cx);
            }
            cx.notify();
        });
        window.focus(&picker.focus_handle(cx));
        self.inline_picker = Some(browse::InlinePicker { picker, _subscription: subscription });
        cx.notify();
    }
}
