//! Follow a foreign key from a loaded row using bound values.

use std::collections::BTreeMap;

use database::{RelationKind, SqlParameter};

use super::{
    cells::GridKey,
    inspector::RowRecord,
    schema_view::relationships::{self, Graph, Node},
    sql_parameters::Bindings,
    *,
};
use crate::picker::PickItem;

pub(super) struct Target {
    pub(super) label: String,
    pub(super) sql: String,
    pub(super) bindings: Bindings,
}

pub(super) fn quote_identifier(part: &str, dialect: database::SqlDialect) -> String {
    match dialect {
        database::SqlDialect::Mysql => format!("`{}`", part.replace('`', "``")),
        database::SqlDialect::SqlServer => format!("[{}]", part.replace(']', "]]")),
        _ => format!("\"{}\"", part.replace('"', "\"\"")),
    }
}

pub(super) fn targets(graph: &Graph, source: &Node, values: &BTreeMap<String, SqlParameter>, dialect: database::SqlDialect) -> Vec<Target> {
    let quote = |part: &str| quote_identifier(part, dialect);
    graph
        .edges()
        .iter()
        .filter(|edge| &edge.from == source && edge.target_visible && (1..=12).contains(&edge.columns.len()))
        .filter_map(|edge| {
            let mut terms = Vec::with_capacity(edge.columns.len());
            let mut bindings = Bindings { names: Vec::new(), values: BTreeMap::new() };
            for (index, (from, to)) in edge.columns.iter().enumerate() {
                let name = format!("key_{}", index + 1);
                let value = values.get(from)?.clone();
                terms.push(format!("{} = {{{{{name}}}}}", quote(to.as_ref()?)));
                bindings.values.insert(name.clone(), value);
                bindings.names.push(name);
            }
            let relation = format!("{}.{}", quote(&edge.to.schema), quote(&edge.to.name));
            let label = format!("{relation} · {}", edge.columns.iter().map(|(from, _)| quote(from)).collect::<Vec<_>>().join(", "));
            let sql = format!("SELECT * FROM {relation} WHERE {}", terms.join(" AND "));
            Some(Target { label, sql, bindings })
        })
        .collect()
}

impl DatabasePage {
    pub(super) fn follow_sqlite_foreign_key(&mut self, key: GridKey, window: &mut Window, cx: &mut Context<Self>) {
        let Some((relation, output)) = self.sqlite_foreign_key_source(key, cx) else { return };
        let Some(catalog) = &self.catalog else { return };
        let row = output.cell.map_or(0, |cell| cell.row);
        let values = RowRecord { row, preview: &output.snapshot.preview, snapshot: Some(&output.snapshot) }.lookup_values();
        let source = Node { schema: "main".into(), name: relation.name.clone() };
        let relation = relation.clone();
        let path = catalog.path.clone();
        let identity = catalog.identity.clone();
        let revision = self.catalog_revision;
        let focus = self.record_follow_focus.clone();
        let task = cx.background_spawn(async move {
            if SqliteFileIdentity::read(&path).ok().as_ref() != Some(&identity) {
                return Err(t("The SQLite file changed. Open it again.").to_owned());
            }
            let schema = database::sqlite_schema(&path).map_err(|error| tf("Could not read the SQLite schema. {}", &[&error]))?;
            let graph = relationships::sqlite_graph(&schema, &relation);
            Ok(targets(&graph, &source, &values, database::SqlDialect::Sqlite))
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |page, window, cx| {
                if page.catalog_revision != revision
                    || page.sqlite_foreign_key_source(key, cx).is_none_or(|(_, output)| output.cell.map_or(0, |cell| cell.row) != row)
                {
                    return;
                }
                match result {
                    Ok(targets) if !targets.is_empty() => page.pick_sqlite_related_record(key, row, targets, focus, window, cx),
                    Ok(_) => page.info = Some(t("No reachable foreign-key records for this row.").into()),
                    Err(error) => page.error = Some(error),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn sqlite_foreign_key_source(&self, key: GridKey, cx: &App) -> Option<(&Relation, &Output)> {
        if self.inline_picker.is_some() || !self.tabs.can_open_sql() {
            return None;
        }
        self.ready_sqlite_browse(key.tab, cx)?;
        let tab = self.tabs.active()?;
        let TabKind::Data(relation) = &tab.kind else { return None };
        let output = tab.state.output.as_ref()?;
        (relation.kind == RelationKind::Table && output.revision == key.revision && output.row_inspector.is_some()).then_some((relation, output))
    }

    fn pick_sqlite_related_record(&mut self, key: GridKey, row: usize, targets: Vec<Target>, focus: FocusHandle, window: &mut Window, cx: &mut Context<Self>) {
        let items = targets.iter().map(|target| PickItem { label: target.label.clone().into(), detail: None, keys: None }).collect();
        let picker = cx.new(|cx| Picker::new(vec![Source::List { prefix: "", items }], t("Choose a related record"), "", None, cx));
        let mut targets = Some(targets);
        let subscription = cx.subscribe_in(&picker, window, move |page, picker, event: &PickerEvent, window, cx| {
            if page.inline_picker.as_ref().is_none_or(|active| &active.picker != picker) || !matches!(event, PickerEvent::Confirm(_) | PickerEvent::Dismiss) {
                return;
            }
            page.inline_picker = None;
            if page.sqlite_foreign_key_source(key, cx).is_some_and(|(_, output)| output.cell.map_or(0, |cell| cell.row) == row) {
                window.focus(&focus);
                if let PickerEvent::Confirm(Pick::Item { source: 0, index }) = event
                    && let Some(target) = targets.take().and_then(|targets| targets.into_iter().nth(*index))
                {
                    page.run_sqlite_bound_query(&target.sql, target.bindings, window, cx);
                }
            }
            cx.notify();
        });
        window.focus(&picker.focus_handle(cx));
        self.inline_picker = Some(browse::InlinePicker { picker, _subscription: subscription });
    }
}
