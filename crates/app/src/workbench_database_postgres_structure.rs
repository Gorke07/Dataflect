//! Load and compare read-only remote relation snapshots.

use std::collections::BTreeMap;

use super::super::schema_view::relationships::Graph;
use super::{
    driver::{RelationStructure, RemoteRelation},
    workspace::{Session, display_text, structure_ui},
    *,
};

pub(super) struct State {
    pub(super) snapshot: Option<RelationStructure>,
    pub(super) comparison: Option<Comparison>,
    diagram: Option<Graph>,
    diagram_open: bool,
    focus: [FocusHandle; 4],
}

impl State {
    pub(super) fn new(cx: &mut Context<DatabasePage>) -> Self {
        Self { snapshot: None, comparison: None, diagram: None, diagram_open: false, focus: std::array::from_fn(|_| cx.focus_handle()) }
    }

    pub(super) fn visible_diagram(&self) -> Option<&Graph> {
        self.diagram.as_ref().filter(|_| self.diagram_open)
    }

    #[cfg(test)]
    pub(super) fn focus_diagram_action(&self, window: &mut Window) {
        window.focus(&self.focus[Action::Diagram as usize]);
    }
}

#[derive(Clone, Copy)]
enum Action {
    Refresh,
    Compare,
    Back,
    Diagram,
}

impl Action {
    fn label(self, diagram_open: bool, engine: Engine) -> (&'static str, &'static str) {
        match self {
            Self::Refresh => ("postgres-refresh-structure", t("Refresh structure")),
            Self::Compare => ("postgres-compare-structure", if engine == Engine::SqlServer { t("Compare columns…") } else { t("Compare structure…") }),
            Self::Back => ("postgres-back-to-structure", t("Back to structure")),
            Self::Diagram => ("postgres-er-diagram", if diagram_open { t("Back to structure") } else { t("ER diagram") }),
        }
    }

    fn activate(self, page: &mut DatabasePage, window: &mut Window, cx: &mut Context<DatabasePage>) {
        match self {
            Self::Refresh => page.load_postgres_structure(window, cx),
            Self::Compare => page.choose_structure_target(window, cx),
            Self::Diagram => page.toggle_postgres_diagram(window, cx),
            Self::Back => {
                if let Some(session) = page.postgres.session.as_mut().filter(|session| session.structure_active()) {
                    session.data.structure.comparison = None;
                    window.focus(&session.data.structure.focus[Self::Compare as usize]);
                    cx.notify();
                }
            }
        }
    }
}

impl DatabasePage {
    fn toggle_postgres_diagram(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.available_structure(cx) else { return };
        let Some(relation) = session.data.selected.as_ref().filter(|relation| relation.kind == "table" && session.endpoint.engine.has_relationships()) else {
            return;
        };
        let structure = &session.data.structure;
        if structure.comparison.is_some() || !structure.snapshot.as_ref().is_some_and(|snapshot| &snapshot.relation == relation) {
            return;
        }
        if structure.diagram.is_some() {
            if let Some(session) = self.postgres.session.as_mut() {
                session.data.structure.diagram_open = !session.data.structure.diagram_open;
                session.reset_structure_scroll();
                cx.notify();
            }
            return;
        }

        let relation = relation.clone();
        let owner = session.data_identity();
        let endpoint = session.endpoint.clone();
        let password = session.password.clone();
        let ca = session.ca.clone();
        let (id, token) = self.postgres.start_work(WorkKind::ReadingStructure);
        let requested = relation.clone();
        let task = cx.background_spawn(async move { driver::relationships(endpoint, password, ca.as_deref(), &requested, &token) });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |page, _, cx| {
                if !page.postgres.finish_work(id) {
                    return;
                }
                let Some(session) =
                    page.postgres.session.as_mut().filter(|session| session.data_identity() == owner && session.data.selected.as_ref() == Some(&relation))
                else {
                    return;
                };
                match result {
                    Ok(graph) => {
                        session.data.structure.diagram = Some(graph);
                        session.data.structure.diagram_open = true;
                        session.reset_structure_scroll();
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

    pub(super) fn load_postgres_structure(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.available_structure(cx) else { return };
        let Some(relation) = &session.data.selected else { return };
        self.read_postgres_structure(relation.clone(), None, window, cx);
    }

    fn available_structure(&self, cx: &App) -> Option<&Session> {
        if self.postgres.running() || self.postgres.picker.is_some() || self.choosing_file || !cx.global::<Settings>().database_enabled {
            return None;
        }
        self.postgres.session.as_ref().filter(|session| session.structure_active())
    }

    fn choose_structure_target(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.available_structure(cx) else { return };
        let Some(scope) = ComparisonScope::for_engine(session.endpoint.engine) else { return };
        let Some(snapshot) = session.data.structure.snapshot.as_ref().filter(|snapshot| session.data.selected.as_ref() == Some(&snapshot.relation)) else {
            return;
        };
        if !scope.complete(snapshot) {
            self.postgres.notice = Some(scope.incomplete());
            cx.notify();
            return;
        }
        let source = snapshot.relation.clone();
        let owner = session.data_identity();
        let choices = session.catalog.relations.iter().filter(|relation| scope.comparable(&source, relation)).cloned().collect::<Vec<_>>();
        if choices.is_empty() {
            return;
        }
        let items = choices.iter().map(|relation| pick_item(&relation_label(relation), None)).collect();
        let picker = cx.new(|cx| Picker::new(vec![Source::List { prefix: "", items }], t("Choose a relation to compare"), "", None, cx));
        self.set_postgres_picker(
            picker,
            move |page, _, pick, window, cx| {
                page.dismiss_postgres_picker(window, cx);
                if let Pick::Item { index, .. } = pick
                    && let Some(target) = choices.get(index)
                    && page.postgres.session.as_ref().is_some_and(|session| session.data_identity() == owner && session.data.selected.as_ref() == Some(&source))
                {
                    page.read_postgres_structure(target.clone(), Some(source.clone()), window, cx);
                }
            },
            window,
            cx,
        );
    }

    fn read_postgres_structure(&mut self, relation: RemoteRelation, source: Option<RemoteRelation>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.available_structure(cx) else { return };
        let scope = ComparisonScope::for_engine(session.endpoint.engine);
        if source.as_ref().is_some_and(|source| !scope.is_some_and(|scope| scope.comparable(source, &relation))) {
            return;
        }
        let endpoint = session.endpoint.clone();
        let password = session.password.clone();
        let ca = session.ca.clone();
        let owner = session.data_identity();
        let compared = source.is_some();
        let refresh_source = source.clone().filter(|_| scope == Some(ComparisonScope::Columns));
        let (id, token) = self.postgres.start_work(if compared { WorkKind::ComparingStructure } else { WorkKind::ReadingStructure });
        let task = cx.background_spawn(async move {
            let current =
                refresh_source.as_ref().map(|source| driver::structure(endpoint.clone(), password.clone(), ca.as_deref(), source, &token)).transpose()?;
            let target = driver::structure(endpoint, password, ca.as_deref(), &relation, &token)?;
            Ok::<_, driver::ProbeError>((current, target))
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |page, window, cx| {
                if !page.postgres.finish_work(id) {
                    return;
                }
                let Some(session) = page.postgres.session.as_mut().filter(|session| session.data_identity() == owner) else { return };
                match result {
                    Ok((current, snapshot)) => {
                        if let Some(source) = source {
                            if let Some(before) = session
                                .data
                                .structure
                                .snapshot
                                .as_ref()
                                .filter(|before| before.relation == source && session.data.selected.as_ref() == Some(&source))
                                && let Some(scope) = scope
                            {
                                let before = match scope {
                                    ComparisonScope::Columns => current.as_ref(),
                                    ComparisonScope::Structure => Some(before),
                                };
                                let comparison = before.and_then(|before| Comparison::new(scope, session.endpoint.engine, before, &snapshot, cx));
                                match comparison {
                                    Some(comparison) => {
                                        if session.structure_active() {
                                            window.focus(&comparison.focus);
                                        }
                                        session.data.structure.comparison = Some(comparison);
                                    }
                                    None => page.postgres.notice = Some(scope.incomplete()),
                                }
                            }
                        } else if session.data.selected.as_ref() == Some(&snapshot.relation) {
                            session.data.structure.snapshot = Some(snapshot);
                            session.data.structure.comparison = None;
                            session.data.structure.diagram = None;
                            session.data.structure.diagram_open = false;
                            session.reset_structure_scroll();
                        }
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

    pub(super) fn copy_postgres_definition(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.available_structure(cx) else { return };
        let Some(snapshot) = session.data.structure.snapshot.as_ref().filter(|snapshot| session.data.selected.as_ref() == Some(&snapshot.relation)) else {
            return;
        };
        let Some(definition) = snapshot.definition.as_ref().filter(|definition| !definition.truncated && !definition.text.is_empty()) else { return };
        cx.write_to_clipboard(gpui::ClipboardItem::new_string(definition.text.clone()));
        self.postgres.notice = Some(Notice::StructureCopied);
        cx.notify();
    }

    pub(super) fn postgres_structure_toolbar(&self, session: &Session, available: bool, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let comparing = session.data.structure.comparison.is_some();
        let diagram_open = session.data.structure.diagram_open;
        let has_table = session
            .data
            .structure
            .snapshot
            .as_ref()
            .is_some_and(|snapshot| snapshot.relation.kind == "table" && session.data.selected.as_ref() == Some(&snapshot.relation));
        let can_compare = session.data.structure.snapshot.as_ref().is_some_and(|snapshot| {
            session.data.selected.as_ref() == Some(&snapshot.relation)
                && ComparisonScope::for_engine(session.endpoint.engine).is_some_and(|scope| {
                    (scope == ComparisonScope::Columns || scope.complete(snapshot))
                        && session.catalog.relations.iter().any(|target| scope.comparable(&snapshot.relation, target))
                })
        });
        let available = available && self.postgres.picker.is_none();
        let show_compare = session.endpoint.engine.supports_full_workspace() || session.endpoint.engine == Engine::SqlServer && has_table;
        div()
            .flex()
            .flex_none()
            .flex_wrap()
            .items_center()
            .gap(px(6.))
            .px(px(8.))
            .py(px(5.))
            .border_b_1()
            .border_color(c(p.border))
            .when(comparing, |row| row.child(self.structure_button(session, Action::Back, available, p, cx)))
            .child(self.structure_button(session, Action::Refresh, available && session.data.selected.is_some(), p, cx))
            .when(show_compare && !diagram_open, |row| row.child(self.structure_button(session, Action::Compare, available && can_compare, p, cx)))
            .when(!comparing && has_table && session.endpoint.engine.has_relationships(), |row| {
                row.child(self.structure_button(session, Action::Diagram, available, p, cx))
            })
    }

    fn structure_button(&self, session: &Session, action: Action, enabled: bool, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let (id, label) = action.label(session.data.structure.diagram_open, session.endpoint.engine);
        let focus = &session.data.structure.focus[action as usize];
        let mut semantic = Control::new(t("Database Manager"), id, accesskit::Role::Button, label).focus(focus.clone());
        semantic.disabled = !enabled;
        if enabled {
            semantic = semantic.on_entity(cx.entity().downgrade(), move |page, window, cx| action.activate(page, window, cx));
        }
        div()
            .id(id)
            .debug_selector(move || id.into())
            .relative()
            .track_focus(&focus.clone().tab_stop(enabled))
            .h(px(26.))
            .px(px(9.))
            .flex()
            .items_center()
            .rounded(px(theme::radius::SM))
            .border_1()
            .border_color(c(p.border))
            .focus(|button| button.border_color(c(p.accent)))
            .child(control(semantic))
            .child(label)
            .when_else(
                enabled,
                |button| {
                    button
                        .cursor_pointer()
                        .hover(|element| element.bg(c(p.surface_hover)))
                        .on_click(cx.listener(move |page, event: &gpui::ClickEvent, window, cx| {
                            if !event.is_keyboard() {
                                action.activate(page, window, cx);
                            }
                        }))
                        .on_key_down(cx.listener(move |page, event: &gpui::KeyDownEvent, window, cx| {
                            if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                                cx.stop_propagation();
                                action.activate(page, window, cx);
                            }
                        }))
                },
                |button| button.text_color(c(p.text_muted)),
            )
    }
}

fn relation_label(relation: &RemoteRelation) -> String {
    format!("{}.{}", display_text(&relation.schema), display_text(&relation.name))
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum ComparisonScope {
    Columns,
    Structure,
}

impl ComparisonScope {
    fn for_engine(engine: Engine) -> Option<Self> {
        if engine == Engine::SqlServer { Some(Self::Columns) } else { engine.supports_full_workspace().then_some(Self::Structure) }
    }

    fn comparable(self, source: &RemoteRelation, target: &RemoteRelation) -> bool {
        source != target && source.kind == target.kind && (self == Self::Structure || source.kind == "table")
    }

    fn complete(self, snapshot: &RelationStructure) -> bool {
        match self {
            Self::Columns => snapshot.sql_server_columns_complete(),
            Self::Structure => snapshot.is_complete(),
        }
    }

    fn incomplete(self) -> Notice {
        match self {
            Self::Columns => Notice::SqlServerColumnComparisonIncomplete,
            Self::Structure => Notice::StructureIncomplete,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Category {
    Column,
    Constraint,
    Index,
    Definition,
}

impl Category {
    fn label(self) -> &'static str {
        match self {
            Self::Column => t("Column"),
            Self::Constraint => t("Constraint"),
            Self::Index => t("Index"),
            Self::Definition => t("Definition"),
        }
    }
}

type EntryKey = (Category, String, Option<String>);
type Entries = BTreeMap<EntryKey, Vec<String>>;

fn entries(scope: ComparisonScope, engine: Engine, snapshot: &RelationStructure) -> Entries {
    let mut parts = BTreeMap::new();
    for (position, column) in snapshot.columns.iter().enumerate() {
        let mut labels = vec![format!("{}. {}", position + 1, column.data_type), if column.nullable { "NULL" } else { "NOT NULL" }.into()];
        if column.primary_key > 0 {
            labels.push(tf("Primary key {}", &[&column.primary_key]));
        }
        if column.identity {
            labels.push(structure_ui::column_identity_label(engine).into());
        }
        if column.generated {
            labels.push(t("Generated").into());
        }
        if let Some(text) = &column.default {
            labels.push(format!("{} · {}", structure_ui::column_expression_label(column.generated), text.text));
        }
        parts.insert((Category::Column, column.name.clone(), None), labels);
    }
    if scope == ComparisonScope::Columns {
        return parts;
    }
    for constraint in &snapshot.constraints {
        parts.insert(
            (Category::Constraint, constraint.name.clone(), Some(constraint.kind.clone())),
            vec![constraint.kind.clone(), constraint.definition.text.clone()],
        );
    }
    for index_parts in snapshot.indexes.chunk_by(|a, b| a.name == b.name) {
        let index = &index_parts[0];
        let mut labels = vec![index.kind.clone(), index.method.clone()];
        for part in index_parts {
            let mut label = format!("{}. {}", part.position, part.key_part.text);
            if !part.details.is_empty() {
                label.push_str(" · ");
                label.push_str(&part.details);
            }
            labels.push(label);
        }
        if let Some(predicate) = &index.predicate {
            labels.push(format!("WHERE {}", predicate.text));
        }
        parts.insert((Category::Index, index.name.clone(), None), labels);
    }
    if let Some(definition) = &snapshot.definition {
        parts.insert((Category::Definition, String::new(), None), vec![definition.text.clone()]);
    }
    parts
}

struct Change {
    category: Category,
    name: String,
    before: Option<Vec<String>>,
    after: Option<Vec<String>>,
}

pub(super) struct Comparison {
    scope: ComparisonScope,
    source: RemoteRelation,
    target: RemoteRelation,
    changes: Vec<Change>,
    focus: FocusHandle,
    scroll: gpui::ScrollHandle,
}

impl Comparison {
    fn new(scope: ComparisonScope, engine: Engine, before: &RelationStructure, after: &RelationStructure, cx: &mut Context<DatabasePage>) -> Option<Self> {
        if !scope.comparable(&before.relation, &after.relation) || !scope.complete(before) || !scope.complete(after) {
            return None;
        }
        let mut target = entries(scope, engine, after);
        let mut changes = entries(scope, engine, before)
            .into_iter()
            .filter_map(|(key, before)| {
                let after = target.remove(&key);
                (after.as_ref() != Some(&before)).then(|| change(key, Some(before), after))
            })
            .collect::<Vec<_>>();
        changes.extend(target.into_iter().map(|(key, after)| change(key, None, Some(after))));
        Some(Self {
            scope,
            source: before.relation.clone(),
            target: after.relation.clone(),
            changes,
            focus: cx.focus_handle(),
            scroll: gpui::ScrollHandle::new(),
        })
    }

    #[cfg(test)]
    pub(super) fn difference_count(&self) -> usize {
        self.changes.len()
    }
}

fn change((category, name, _): EntryKey, before: Option<Vec<String>>, after: Option<Vec<String>>) -> Change {
    Change { category, name, before, after }
}

pub(super) fn render_comparison(comparison: &Comparison, p: &Palette) -> impl IntoElement {
    let source = relation_label(&comparison.source);
    let target = relation_label(&comparison.target);
    let scroll = comparison.scroll.clone();
    let columns_only = comparison.scope == ComparisonScope::Columns;
    div()
        .id("postgres-structure-comparison")
        .debug_selector(|| "postgres-structure-comparison".into())
        .relative()
        .track_focus(&comparison.focus.clone().tab_stop(true))
        .track_scroll(&comparison.scroll)
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .min_w_0()
        .gap(px(8.))
        .p(px(10.))
        .border_1()
        .border_color(c(p.bg))
        .focus(|panel| panel.border_color(c(p.accent)))
        .on_key_down(move |event: &gpui::KeyDownEvent, window, cx| {
            let offset = scroll.offset();
            let page = scroll.bounds().size.height;
            let end = -scroll.max_offset().height;
            let y = match event.keystroke.key.as_str() {
                "up" => offset.y + px(24.),
                "down" => offset.y - px(24.),
                "pageup" => offset.y + page,
                "pagedown" => offset.y - page,
                "home" => px(0.),
                "end" => end,
                _ => return,
            };
            scroll.set_offset(gpui::point(offset.x, y.clamp(end, px(0.))));
            window.refresh();
            cx.stop_propagation();
        })
        .child(control(
            Control::new(t("Database Manager"), "postgres-structure-comparison", accesskit::Role::Group, t("Structure comparison"))
                .focus(comparison.focus.clone()),
        ))
        .when_else(
            columns_only && comparison.changes.is_empty(),
            |panel| {
                let message = t("No differences in the compared column metadata.");
                panel.child(structure_ui::comparison_endpoints(&source, &target, p)).child(
                    div()
                        .relative()
                        .text_color(c(p.text_muted))
                        .child(control(Control::text(t("Database Manager"), "postgres-comparison-count", accesskit::Role::Status, message)))
                        .child(message),
                )
            },
            |panel| panel.child(structure_ui::comparison_header(&source, &target, comparison.changes.len(), p)),
        )
        .when(columns_only, |panel| {
            let detail = t("Compares column order, types, nullability, primary-key positions, identity and generated flags, and expressions.");
            panel.child(
                div()
                    .relative()
                    .text_color(c(p.text_muted))
                    .child(control(Control::text(t("Database Manager"), "postgres-column-comparison-scope", accesskit::Role::Label, detail)))
                    .child(detail),
            )
        })
        .children(comparison.changes.iter().enumerate().map(|(index, entry)| {
            let label = entry.category.label();
            let title = if entry.name.is_empty() { label.into() } else { format!("{label} · {}", display_text(&entry.name)) };
            structure_ui::comparison_row(index, title, entry.before.as_deref(), entry.after.as_deref(), p)
        }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn native_workspace_diagrams_visible_foreign_keys(cx: &mut gpui::TestAppContext) {
        let Ok(flavor) = std::env::var("DATAFLECT_TEST_COMPARISON_ENGINE") else {
            crate::test_sshd::skip_missing("native-schema-comparison-fixture");
            return;
        };
        let engine = match flavor.as_str() {
            "postgres" => Engine::Postgres,
            "mysql" | "mariadb" => Engine::Mysql,
            _ => panic!("unexpected relationship fixture engine"),
        };
        let env = |name: &str| std::env::var(format!("DATAFLECT_TEST_COMPARISON_{name}")).unwrap();
        let endpoint = Endpoint::parse_for(engine, &env("TARGET")).unwrap();
        let ca = read_ca(Path::new(&env("TARGET_CA"))).unwrap();
        let focal = env("ER_RELATION");
        let parent = env("ER_PARENT");
        let child = env("ER_CHILD");
        let quoted = env("ER_QUOTED");
        let hidden = env("ER_HIDDEN");
        let hidden_inbound = env("ER_HIDDEN_INBOUND");

        let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
        cx.simulate_resize(gpui::size(px(1280.), px(800.)));
        workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
        let page = workbench.read_with(cx, |workbench, _| match workbench.tabs.page.clone() {
            Some(Page::Database(page)) => page,
            _ => panic!("Database Manager did not open"),
        });
        page.update_in(cx, |page, window, cx| {
            page.connect_postgres(endpoint, Some(ca), None, env("TARGET_PASSWORD"), window, cx);
        });
        cx.run_until_parked();

        let open_relation = |cx: &mut gpui::VisualTestContext, name: &str| {
            page.update_in(cx, |page, window, cx| {
                let filter = page.postgres.session.as_ref().unwrap().catalog_filter();
                filter.update(cx, |field, cx| field.set_text(name, cx));
                window.focus(&filter.focus_handle(cx));
            });
            cx.run_until_parked();
            cx.simulate_keystrokes("enter");
            cx.run_until_parked();
        };
        let click = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
            let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is not painted"));
            cx.simulate_click(bounds.center(), gpui::Modifiers::none());
            cx.run_until_parked();
        };
        open_relation(cx, &focal);
        let preview = page.read_with(cx, |page, _| {
            let data = &page.postgres.session.as_ref().unwrap().data;
            assert_eq!(data.selected.as_ref().unwrap().name, focal);
            data.preview.clone().unwrap()
        });
        click(cx, "postgres-structure-view");
        click(cx, "postgres-er-diagram");
        assert!(cx.debug_bounds("database-er-diagram").is_some());
        page.read_with(cx, |page, _| {
            let graph = page
                .postgres
                .session
                .as_ref()
                .unwrap()
                .data
                .structure
                .visible_diagram()
                .unwrap_or_else(|| panic!("diagram failed: {:?}", page.postgres.notice.as_ref().map(Notice::label)));
            assert_eq!(graph.edges().len(), 4);
            let edge = |name: &str| graph.edges().iter().find(|edge| edge.name.as_deref() == Some(name)).unwrap();
            let composite = edge("er_focal_parent_fk");
            assert_eq!((&composite.from.name, &composite.to.name), (&focal, &parent));
            assert_eq!(composite.columns, [("parent_tenant".into(), Some("tenant_id".into())), ("parent_id".into(), Some("id".into()))]);
            assert_eq!(composite.on_update, "CASCADE");
            let inbound = edge("er_child_focal_fk");
            assert_eq!((&inbound.from.name, &inbound.to.name), (&child, &focal));
            assert_eq!(inbound.columns, [("focal_tenant".into(), Some("tenant_id".into())), ("focal_id".into(), Some("id".into()))]);
            let own = edge("er_focal_self_fk");
            assert_eq!(own.from, own.to);
            assert_eq!(own.on_delete, "SET NULL");
            assert_eq!(edge("er_focal_quoted_fk").to.name, quoted);
            assert!(graph.edges().iter().all(|edge| edge.to.name != hidden && edge.from.name != hidden_inbound));
        });

        click(cx, "postgres-er-diagram");
        page.read_with(cx, |page, _| {
            let data = &page.postgres.session.as_ref().unwrap().data;
            assert!(data.structure.visible_diagram().is_none());
            assert!(data.structure.snapshot.is_some());
            assert_eq!(data.preview.as_ref(), Some(&preview));
        });
        open_relation(cx, &env("ER_EMPTY"));
        click(cx, "postgres-er-diagram");
        page.read_with(cx, |page, _| {
            let graph = page.postgres.session.as_ref().unwrap().data.structure.visible_diagram().unwrap();
            assert!(graph.edges().is_empty());
        });
    }
}
