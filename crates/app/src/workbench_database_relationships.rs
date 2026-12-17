//! A bounded, read-only graph of the foreign keys incident to a relation.

use std::collections::BTreeMap;

use super::*;

const MAX_EDGES: usize = 32;
const MAX_MAPPINGS_SHOWN: usize = 24;
const MAX_LABEL_CHARS: usize = 120;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(in super::super) struct Node {
    pub(in super::super) schema: String,
    pub(in super::super) name: String,
}

impl Node {
    pub(in super::super) fn label(&self) -> String {
        format!("{}.{}", quoted_label(&self.schema), quoted_label(&self.name))
    }
}

#[derive(Clone, Debug)]
pub(in super::super) struct Edge {
    pub(in super::super) name: Option<String>,
    pub(in super::super) from: Node,
    pub(in super::super) to: Node,
    pub(in super::super) target_visible: bool,
    pub(in super::super) columns: Vec<(String, Option<String>)>,
    pub(in super::super) on_update: String,
    pub(in super::super) on_delete: String,
}

#[derive(Debug)]
pub(in super::super) struct Graph {
    focal: Node,
    edges: Vec<Edge>,
    omitted: usize,
    limited: bool,
}

impl Graph {
    pub(in super::super) fn new(focal: Node, limited: bool) -> Self {
        Self { focal, edges: Vec::new(), omitted: 0, limited }
    }

    pub(in super::super) fn add(&mut self, edge: Edge) {
        if self.edges.len() == MAX_EDGES {
            self.omitted += 1;
        } else {
            self.edges.push(edge);
        }
    }

    pub(in super::super) fn edges(&self) -> &[Edge] {
        &self.edges
    }

    #[cfg(test)]
    pub(in super::super) fn limited(&self) -> bool {
        self.limited
    }
}

pub(in super::super) fn sqlite_graph(schema: &database::SchemaInventory, focal: &database::Relation) -> Graph {
    let focal = Node { schema: "main".into(), name: focal.name.clone() };
    let mut graph = Graph::new(focal.clone(), false);
    for edge in sqlite_edges(schema).into_iter().filter(|edge| edge.from == focal || edge.target_visible && edge.to == focal) {
        graph.add(edge);
    }
    graph
}

pub(in super::super) fn sqlite_edges(schema: &database::SchemaInventory) -> Vec<Edge> {
    use database::RelationKind;

    let node = |name: &str| Node { schema: "main".into(), name: name.into() };
    let tables = schema
        .relations
        .iter()
        .filter(|item| item.relation.kind == RelationKind::Table)
        .map(|item| (item.relation.name.to_ascii_lowercase(), item))
        .collect::<BTreeMap<_, _>>();
    let mut edges = Vec::new();
    for source in schema.relations.iter().filter(|item| item.relation.kind == RelationKind::Table) {
        for key in &source.foreign_keys {
            let target = tables.get(&key.target_table.to_ascii_lowercase());
            let target_name = target.map_or(key.target_table.as_str(), |target| target.relation.name.as_str());
            let columns = key
                .columns
                .iter()
                .map(|pair| {
                    let name = match (&pair.to, target) {
                        (Some(declared), target) => Some(
                            target
                                .and_then(|target| target.columns.iter().find(|column| column.name.eq_ignore_ascii_case(declared)))
                                .map_or_else(|| declared.clone(), |column| column.name.clone()),
                        ),
                        (None, Some(target)) => pair
                            .ordinal
                            .checked_add(1)
                            .and_then(|ordinal| target.columns.iter().find(|column| column.primary_key_order == Some(ordinal)))
                            .map(|column| column.name.clone()),
                        (None, None) => None,
                    };
                    let source_name = source.columns.iter().find(|column| column.name.eq_ignore_ascii_case(&pair.from));
                    (source_name.map_or(&pair.from, |column| &column.name).clone(), name)
                })
                .collect();
            edges.push(Edge {
                name: None,
                from: node(&source.relation.name),
                to: node(target_name),
                target_visible: target.is_some(),
                columns,
                on_update: key.on_update.clone(),
                on_delete: key.on_delete.clone(),
            });
        }
    }
    edges
}

pub(in super::super) fn diagram(graph: &Graph, p: &Palette) -> impl IntoElement {
    let focal = graph.focal.label();
    div()
        .id("database-er-diagram")
        .debug_selector(|| "database-er-diagram".into())
        .relative()
        .flex()
        .flex_col()
        .flex_none()
        .gap(px(9.))
        .child(control(Control::text(t("Database Manager"), "database-er-diagram", accesskit::Role::Group, t("ER diagram"))))
        .child(
            div()
                .relative()
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .child(control(Control::text(t("Database Manager"), "database-er-focal", accesskit::Role::Heading, &focal)))
                .child(focal),
        )
        .child(note(t("Foreign keys point from the referencing table to the referenced table."), p))
        .when(graph.edges.is_empty(), |body| body.child(note(t("No foreign keys are visible for this relation."), p)))
        .when(graph.limited, |body| body.child(note(t("Some foreign keys could not be verified with this connection."), p)))
        .children(graph.edges.iter().enumerate().map(|(index, edge)| draw_edge(index, edge, &graph.focal, p)))
        .when(graph.omitted > 0, |body| body.child(note(tf("{} additional foreign keys are outside this diagram.", &[&graph.omitted]), p)))
}

fn draw_edge(index: usize, edge: &Edge, focal: &Node, p: &Palette) -> gpui::Div {
    let direction = if edge.from == edge.to {
        t("Self-reference")
    } else if &edge.from == focal {
        t("Outbound foreign key")
    } else {
        t("Inbound foreign key")
    };
    let title = edge.name.as_ref().map_or_else(|| direction.to_owned(), |name| format!("{direction} · {}", quoted_label(name)));
    div()
        .relative()
        .flex()
        .flex_col()
        .flex_none()
        .gap(px(5.))
        .p(px(8.))
        .border_1()
        .border_color(c(p.border))
        .rounded(px(theme::radius::SM))
        .child(control(Control::text(
            t("Database Manager"),
            format!("database-er-edge-{index}"),
            accesskit::Role::Label,
            format!("{title} · {} → {}", edge.from.label(), edge.to.label()),
        )))
        .child(div().font_weight(gpui::FontWeight::SEMIBOLD).child(title))
        .child(
            div()
                .flex()
                .items_center()
                .child(node_card(&edge.from, &edge.from == focal, p))
                .child(div().w(px(20.)).h(px(1.)).bg(c(p.accent)))
                .child(div().text_color(c(p.accent)).child("▸"))
                .child(node_card(&edge.to, &edge.to == focal, p)),
        )
        .when(!edge.target_visible, |row| row.child(note(t("The referenced table is unavailable."), p)))
        .children(edge.columns.iter().take(MAX_MAPPINGS_SHOWN).enumerate().map(|(position, (from, to))| {
            let source = quoted_label(from);
            let target = to.as_deref().map_or_else(|| t("Unresolved primary key column").into(), quoted_label);
            div()
                .relative()
                .flex()
                .items_center()
                .font_family(ui::MONO_FONT)
                .child(control(Control::text(
                    t("Database Manager"),
                    format!("database-er-key-{index}-{position}"),
                    accesskit::Role::Label,
                    format!("{source} → {target}"),
                )))
                .child(div().flex_1().min_w_0().px(px(7.)).child(source))
                .child(div().w(px(28.)).text_color(c(p.text_muted)).child("→"))
                .child(div().flex_1().min_w_0().px(px(7.)).child(target))
        }))
        .when(edge.columns.len() > MAX_MAPPINGS_SHOWN, |row| {
            row.child(note(tf("Showing {} of {} foreign-key column pairs.", &[&MAX_MAPPINGS_SHOWN, &edge.columns.len()]), p))
        })
        .child(note(format!("ON UPDATE {} · ON DELETE {}", safe_label(&edge.on_update), safe_label(&edge.on_delete)), p))
}

fn node_card(node: &Node, focal: bool, p: &Palette) -> gpui::Div {
    div()
        .flex_1()
        .min_w_0()
        .rounded(px(theme::radius::SM))
        .border_1()
        .border_color(c(if focal { p.accent } else { p.border }))
        .bg(c(p.surface))
        .p(px(6.))
        .child(div().text_size(px(theme::text::XS.0)).text_color(c(p.text_muted)).truncate().child(safe_label(&node.schema)))
        .child(div().font_weight(gpui::FontWeight::SEMIBOLD).truncate().child(safe_label(&node.name)))
}

fn note(text: impl Into<gpui::SharedString>, p: &Palette) -> gpui::Div {
    div().text_color(c(p.text_muted)).child(text.into())
}

fn quoted_label(name: &str) -> String {
    format!("\"{}\"", safe_label(name).replace('"', "\"\""))
}

fn safe_label(name: &str) -> String {
    let mut chars = name.chars();
    let mut text = chars.by_ref().take(MAX_LABEL_CHARS).map(|ch| if ch.is_control() || ext_manifest::is_deceptive(ch) { '�' } else { ch }).collect::<String>();
    if chars.next().is_some() {
        text.push('…');
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sqlite_er_preserves_composite_order_quoted_names_and_self_links() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let connection = rusqlite::Connection::open(file.path()).unwrap();
        connection
            .execute_batch(
                r#"
                CREATE TABLE "Parent.""key" ("Part One" INTEGER, "Part Two" INTEGER, PRIMARY KEY ("Part Two", "Part One"));
                CREATE TABLE "Child.Table" (id INTEGER PRIMARY KEY, x INTEGER, y INTEGER, prior INTEGER,
                    FOREIGN KEY (X, Y) REFERENCES "parent.""key" ON UPDATE CASCADE,
                    FOREIGN KEY (prior) REFERENCES "Child.Table"(id),
                    FOREIGN KEY (x) REFERENCES "Not Created"(id));
                "#,
            )
            .unwrap();
        let schema = database::sqlite_schema(file.path()).unwrap();
        let child = database::Relation { name: "Child.Table".into(), kind: database::RelationKind::Table };
        let child_graph = sqlite_graph(&schema, &child);
        assert_eq!(child_graph.edges.len(), 3);
        let composite = child_graph.edges.iter().find(|edge| edge.columns.len() == 2).unwrap();
        assert_eq!(composite.to.label(), r#""main"."Parent.""key""#);
        assert_eq!(composite.columns, [("x".into(), Some("Part Two".into())), ("y".into(), Some("Part One".into()))]);
        assert_eq!(composite.on_update, "CASCADE");
        assert!(child_graph.edges.iter().any(|edge| edge.from == edge.to));
        assert!(child_graph.edges.iter().any(|edge| !edge.target_visible));

        let parent = database::Relation { name: "Parent.\"key".into(), kind: database::RelationKind::Table };
        let parent_graph = sqlite_graph(&schema, &parent);
        assert_eq!(parent_graph.edges.len(), 1);
        assert_eq!(parent_graph.edges[0].from.name, child.name);
        assert_eq!(parent_graph.edges[0].to.name, parent.name);
    }
}
