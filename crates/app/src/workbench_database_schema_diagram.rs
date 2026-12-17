//! Interactive foreign-key relationships across the active schema.

use super::{
    inspector::inspector_button,
    schema_view::relationships::{self, Edge, Graph, Node},
    *,
};
use crate::a11y_controls::said;

pub(super) struct DiagramTable {
    pub(super) node: Node,
    pub(super) columns: Vec<(String, String, bool)>,
}

pub(super) struct SchemaGraph {
    pub(super) scope: String,
    pub(super) tables: Vec<DiagramTable>,
    pub(super) edges: Vec<Edge>,
    pub(super) limited: bool,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Owner {
    Local(u64),
    Server(gpui::EntityId),
}

pub(super) struct Diagram {
    owner: Owner,
    cancellation: QueryCancellation,
    data: Option<Result<SchemaGraph, String>>,
    search: Entity<TextField>,
    _search: Subscription,
    selection: Option<usize>,
    close: FocusHandle,
    open_data: FocusHandle,
    compare: FocusHandle,
    table_focus: Vec<FocusHandle>,
    link_focus: Vec<FocusHandle>,
    list_scroll: UniformListScrollHandle,
}

impl Diagram {
    fn new(owner: Owner, cancellation: QueryCancellation, cx: &mut Context<DatabasePage>) -> Self {
        let search = cx.new(|cx| TextField::new(t("Find a table"), cx).with_tab_stop());
        let watch = cx.observe(&search, |_, _, cx| cx.notify());
        Self {
            owner,
            cancellation,
            data: None,
            search,
            _search: watch,
            selection: None,
            close: cx.focus_handle(),
            open_data: cx.focus_handle(),
            compare: cx.focus_handle(),
            table_focus: Vec::new(),
            link_focus: Vec::new(),
            list_scroll: UniformListScrollHandle::new(),
        }
    }

    pub(super) fn render(&self, page: &DatabasePage, compact: bool, p: &Palette, cx: &mut Context<DatabasePage>) -> AnyElement {
        let title = self.data.as_ref().and_then(|result| result.as_ref().ok()).map(|data| tf("ER diagram · {}", &[&data.scope]));
        let title = title.unwrap_or_else(|| t("Schema ER diagram").into());
        let state = match self.data.as_ref() {
            None => diagram_status(t("Reading schema…"), p).into_any_element(),
            Some(Err(error)) => diagram_status(error, p).into_any_element(),
            Some(Ok(data)) => self.render_graph(page, data, compact, p, cx),
        };
        div()
            .id("database-schema-er")
            .debug_selector(|| "database-schema-er".into())
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .on_key_down(cx.listener(|page, event: &gpui::KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" {
                    cx.stop_propagation();
                    page.toggle_schema_diagram(window, cx);
                }
            }))
            .child(
                div()
                    .relative()
                    .flex()
                    .items_center()
                    .px(px(12.))
                    .py(px(6.))
                    .border_b_1()
                    .border_color(c(p.border))
                    .child(
                        div()
                            .relative()
                            .flex_1()
                            .child(said(t("Database Manager"), "database-schema-er-title", accesskit::Role::Heading, title.clone()))
                            .child(title),
                    )
                    .child(inspector_button("database-schema-er-close", t("Close"), &self.close, false, p, cx, DatabasePage::toggle_schema_diagram)),
            )
            .child(state)
            .into_any_element()
    }

    fn render_graph(&self, page: &DatabasePage, data: &SchemaGraph, compact: bool, p: &Palette, cx: &mut Context<DatabasePage>) -> AnyElement {
        let query = self.search.read(cx).text().trim().to_lowercase();
        let matches: Vec<_> =
            data.tables.iter().enumerate().filter_map(|(index, table)| table.node.name.to_lowercase().contains(&query).then_some(index)).collect();
        let selected = self.selection.filter(|index| matches.contains(index)).or_else(|| matches.first().copied());
        let search = self.search.clone();
        let focus = search.focus_handle(cx);
        let ticket = search.entity_id();
        let palette = *p;
        let table_list = div()
            .flex()
            .flex_col()
            .min_h_0()
            .min_w_0()
            .p(px(8.))
            .gap(px(6.))
            .border_color(c(p.border))
            .when_else(compact, |list| list.h(px(156.)).flex_none().border_b_1(), |list| list.w(px(220.)).flex_none().border_r_1())
            .child(
                div()
                    .id("database-schema-er-find")
                    .relative()
                    .h(px(29.))
                    .border_1()
                    .border_color(c(p.border))
                    .child(control(Control::new(t("Database Manager"), "database-schema-er-find", accesskit::Role::TextInput, t("Find a table")).focus(focus)))
                    .child(search),
            )
            .child(
                uniform_list(
                    "database-schema-table-list",
                    matches.len(),
                    cx.processor(move |page, range: std::ops::Range<usize>, _, cx| {
                        let Some(diagram) = page.schema_diagram.as_ref().filter(|diagram| diagram.search.entity_id() == ticket) else { return Vec::new() };
                        let Some(Ok(data)) = &diagram.data else { return Vec::new() };
                        range
                            .filter_map(|position| {
                                let &index = matches.get(position)?;
                                let table = data.tables.get(index)?;
                                let focus = diagram.table_focus.get(index)?;
                                Some(inspector_button(
                                    format!("database-schema-table-{index}"),
                                    &table.node.label(),
                                    focus,
                                    selected == Some(index),
                                    &palette,
                                    cx,
                                    move |page, _, cx| page.select_diagram_table(ticket, index, false, cx),
                                ))
                            })
                            .collect()
                    }),
                )
                .track_scroll(self.list_scroll.clone())
                .min_h_0()
                .flex_1(),
            );
        let detail = div()
            .id("database-schema-er-detail")
            .flex_1()
            .min_w_0()
            .min_h_0()
            .overflow_y_scroll()
            .p(px(12.))
            .when(data.limited, |panel| panel.child(diagram_status(t("Some schema metadata could not be loaded."), p)))
            .when_none(&selected, |panel| panel.child(diagram_status(t("No matching tables."), p)))
            .when_some(selected, |panel, index| {
                let table = &data.tables[index];
                let mut graph = Graph::new(table.node.clone(), data.limited);
                let mut related = Vec::new();
                let mut foreign_columns = std::collections::HashSet::new();
                for edge in data.edges.iter().filter(|edge| edge.from == table.node || edge.to == table.node) {
                    graph.add(edge.clone());
                    if edge.from == table.node {
                        foreign_columns.extend(edge.columns.iter().map(|(name, _)| name.as_str()));
                    }
                    let next = if edge.from == table.node { &edge.to } else { &edge.from };
                    if next != &table.node {
                        let outbound = edge.from == table.node;
                        if let Some((_, inbound_seen, outbound_seen)) = related.iter_mut().find(|(node, _, _)| *node == next) {
                            *inbound_seen |= !outbound;
                            *outbound_seen |= outbound;
                        } else {
                            related.push((next, !outbound, outbound));
                        }
                    }
                }
                let entity = div()
                    .flex()
                    .flex_col()
                    .min_w_0()
                    .flex_1()
                    .border_1()
                    .border_color(c(p.border))
                    .rounded(px(theme::radius::SM))
                    .overflow_hidden()
                    .bg(c(p.surface))
                    .child(
                        div().px(px(10.)).py(px(8.)).border_l_2().border_color(c(p.accent)).font_weight(gpui::FontWeight::SEMIBOLD).child(table.node.label()),
                    )
                    .children(table.columns.iter().map(|(column, kind, primary)| {
                        let keys = match (*primary, foreign_columns.contains(column.as_str())) {
                            (true, true) => "PK FK",
                            (true, false) => "PK",
                            (false, true) => "FK",
                            _ => "",
                        };
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .px(px(10.))
                            .py(px(4.))
                            .border_t_1()
                            .border_color(c(p.border))
                            .font_family(ui::MONO_FONT)
                            .child(div().w(px(40.)).flex_none().text_size(px(theme::text::XS.0)).text_color(c(p.accent)).child(keys))
                            .child(div().min_w_0().flex_1().child(column.clone()))
                            .child(div().text_color(c(p.text_muted)).child(kind.clone()))
                    }));
                let neighbors: Vec<_> = related
                    .into_iter()
                    .filter_map(|(node, inbound, outbound)| {
                        let direction = if inbound && outbound {
                            "↔"
                        } else if outbound {
                            "→"
                        } else {
                            "←"
                        };
                        let index = data.tables.iter().position(|candidate| &candidate.node == node)?;
                        Some(inspector_button(
                            format!("database-er-link-{index}"),
                            &format!("{direction} {}", node.label()),
                            &self.link_focus[index],
                            false,
                            p,
                            cx,
                            move |page, window, cx| {
                                page.select_diagram_table(ticket, index, true, cx);
                                if let Some(focus) = page
                                    .schema_diagram
                                    .as_ref()
                                    .filter(|diagram| diagram.search.entity_id() == ticket)
                                    .and_then(|diagram| diagram.table_focus.get(index))
                                {
                                    window.focus(focus);
                                }
                            },
                        ))
                    })
                    .collect();
                let map = div()
                    .flex()
                    .items_center()
                    .pb(px(12.))
                    .when(compact, |map| map.flex_col().items_start())
                    .child(entity.when(compact, |card| card.flex_none().w_full()))
                    .when(!neighbors.is_empty(), |map| {
                        map.child(div().bg(c(p.border)).when_else(compact, |line| line.ml(px(16.)).w(px(1.)).h(px(12.)), |line| line.w(px(18.)).h(px(1.))))
                            .child(div().min_w_0().flex().flex_col().gap(px(6.)).pl(px(8.)).border_l_1().border_color(c(p.border)).children(neighbors))
                    });
                panel
                    .when(page.diagram_table_available(self.owner, &table.node), |panel| {
                        panel.child(
                            div()
                                .flex()
                                .flex_wrap()
                                .gap(px(6.))
                                .pb(px(6.))
                                .child(inspector_button(
                                    "database-schema-er-open-data",
                                    t("Open table data"),
                                    &self.open_data,
                                    false,
                                    p,
                                    cx,
                                    move |page, window, cx| {
                                        page.open_diagram_table(ticket, index, window, cx);
                                    },
                                ))
                                .when(
                                    matches!(self.owner, Owner::Server(_)) && page.can_compare_diagram_table(&table.node.schema, &table.node.name, cx),
                                    |row| {
                                        row.child(inspector_button(
                                            "database-schema-er-compare",
                                            t("Compare table schema…"),
                                            &self.compare,
                                            false,
                                            p,
                                            cx,
                                            move |page, window, cx| {
                                                let Some((Owner::Server(_), node)) = page.diagram_action_table(ticket, index) else { return };
                                                page.compare_diagram_table(&node.schema, &node.name, window, cx);
                                            },
                                        ))
                                    },
                                ),
                        )
                    })
                    .child(map)
                    .child(relationships::diagram(&graph, p))
            });
        div().flex().flex_1().min_h_0().min_w_0().when(compact, |pane| pane.flex_col()).child(table_list).child(detail).into_any_element()
    }
}

fn diagram_status(message: &str, p: &Palette) -> gpui::Div {
    div()
        .relative()
        .p(px(8.))
        .text_color(c(p.text_muted))
        .child(control(Control::live_status(t("Database Manager"), "database-schema-er-status", message)))
        .child(message.to_owned())
}

impl DatabasePage {
    fn schema_diagram_owner(&self) -> Option<Owner> {
        if self.postgres.connected() {
            self.postgres.schema_diagram_owner().map(Owner::Server)
        } else {
            self.catalog.as_ref().map(|_| Owner::Local(self.catalog_revision))
        }
    }

    pub(super) fn schema_diagram_available(&self) -> bool {
        self.schema_diagram.is_some() || self.schema_diagram_owner().is_some()
    }

    pub(super) fn can_open_schema_diagram(&self, cx: &App) -> bool {
        self.schema_diagram.is_some() || self.schema_diagram_available() && self.can_design_table(cx)
    }

    pub(super) fn toggle_schema_diagram(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(diagram) = self.schema_diagram.take() {
            diagram.cancellation.cancel();
            window.focus(&self.toolbar_focus[ToolbarAction::SchemaDiagram as usize]);
            cx.notify();
            return;
        }
        if !self.can_open_schema_diagram(cx) || self.table_designer.is_some() {
            return;
        }
        let Some(owner) = self.schema_diagram_owner() else { return };
        let cancellation = QueryCancellation::default();
        let task = if let Owner::Local(_) = owner {
            let Some(catalog) = &self.catalog else { return };
            let path = catalog.path.clone();
            let identity = catalog.identity.clone();
            cx.background_spawn(async move {
                if SqliteFileIdentity::read(&path).ok().as_ref() != Some(&identity) {
                    return Err(t("The SQLite file changed. Open it again.").into());
                }
                let schema = database::sqlite_schema(&path).map_err(|error| tf("Could not read the SQLite schema. {}", &[&error]))?;
                let edges = relationships::sqlite_edges(&schema);
                let tables = schema
                    .relations
                    .into_iter()
                    .filter(|relation| relation.relation.kind == database::RelationKind::Table)
                    .map(|relation| DiagramTable {
                        node: Node { schema: "main".into(), name: relation.relation.name },
                        columns: relation.columns.into_iter().map(|column| (column.name, column.declared_type, column.primary_key_order.is_some())).collect(),
                    })
                    .collect();
                Ok(SchemaGraph { scope: "main".into(), tables, edges, limited: false })
            })
        } else {
            let Some(task) = self.postgres.schema_diagram_task(cancellation.clone(), cx) else { return };
            task
        };
        let diagram = Diagram::new(owner, cancellation, cx);
        let ticket = diagram.search.entity_id();
        window.focus(&diagram.close);
        self.schema_diagram = Some(diagram);
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |page, window, cx| {
                let expected_owner = page.schema_diagram_owner();
                let Some(diagram) = page.schema_diagram.as_mut().filter(|diagram| diagram.search.entity_id() == ticket) else { return };
                if expected_owner != Some(diagram.owner) {
                    page.toggle_schema_diagram(window, cx);
                    return;
                }
                if let Ok(data) = &result {
                    diagram.table_focus = data.tables.iter().map(|_| cx.focus_handle()).collect();
                    diagram.link_focus = data.tables.iter().map(|_| cx.focus_handle()).collect();
                    window.focus(&diagram.search.focus_handle(cx));
                }
                diagram.data = Some(result);
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn diagram_table_available(&self, owner: Owner, node: &Node) -> bool {
        if self.schema_diagram_owner() != Some(owner) {
            return false;
        }
        match owner {
            Owner::Local(_) => self.diagram_sqlite_index(node).is_some(),
            Owner::Server(_) => self.postgres.has_diagram_table(&node.schema, &node.name),
        }
    }

    fn diagram_sqlite_index(&self, node: &Node) -> Option<usize> {
        self.catalog
            .as_ref()?
            .relations
            .iter()
            .position(|entry| node.schema == "main" && entry.kind == database::RelationKind::Table && entry.name == node.name)
    }

    fn diagram_action_table(&self, ticket: gpui::EntityId, index: usize) -> Option<(Owner, Node)> {
        let diagram = self.schema_diagram.as_ref().filter(|diagram| diagram.search.entity_id() == ticket)?;
        let table = diagram.data.as_ref()?.as_ref().ok()?.tables.get(index)?;
        self.diagram_table_available(diagram.owner, &table.node).then(|| (diagram.owner, table.node.clone()))
    }

    fn open_diagram_table(&mut self, ticket: gpui::EntityId, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if !self.document_switch_allowed(cx) || self.busy || self.sqlite_import_blocks_navigation() {
            return;
        }
        let Some((owner, node)) = self.diagram_action_table(ticket, index) else { return };
        self.toggle_schema_diagram(window, cx);
        match owner {
            Owner::Local(_) => {
                if let Some(index) = self.diagram_sqlite_index(&node) {
                    self.open_relation(index, window, cx);
                    window.focus(&self.tab_focus);
                }
            }
            Owner::Server(_) => self.open_diagram_postgres_table(&node.schema, &node.name, window, cx),
        }
    }

    fn select_diagram_table(&mut self, ticket: gpui::EntityId, index: usize, reveal: bool, cx: &mut Context<Self>) {
        if let Some(diagram) = self.schema_diagram.as_mut().filter(|diagram| diagram.search.entity_id() == ticket && index < diagram.table_focus.len()) {
            diagram.selection = Some(index);
            if reveal {
                if !diagram.search.read(cx).text().is_empty() {
                    diagram.search.update(cx, |search, cx| search.set_text("", cx));
                }
                diagram.list_scroll.scroll_to_item(index, ScrollStrategy::Center);
            }
            cx.notify();
        }
    }
}
