//! Generate copyable PostgreSQL DDL from an inspected SQLite table.
use super::super::{
    inspector::inspector_button,
    related_record::quote_identifier,
    table_designer::{designer_field, valid_name},
};
use super::*;
use database::{SchemaIndexOrigin, SqlDialect};

pub(super) struct Draft {
    schema: Entity<TextField>,
    table: Entity<TextField>,
    copy_focus: FocusHandle,
    _watch: [Subscription; 2],
}

struct Preview {
    sql: Option<String>,
    notes: Vec<String>,
}

fn preview(source: &SchemaRelation, schema: &str, table: &str) -> Preview {
    let dialect = SqlDialect::Postgres;
    let quote = |value: &str| quote_identifier(value, dialect);
    let mut problems = Vec::new();
    if !valid_name(schema, dialect) || !valid_name(table, dialect) {
        problems.push(t("Enter a valid target schema and table name, up to 63 bytes each.").to_owned());
    }
    if source.columns.len() > 1600 {
        problems.push(t("The source exceeds the PostgreSQL limit of 1600 table columns.").to_owned());
    }
    let mut columns = Vec::new();
    let mut key = Vec::new();
    let mut nullable_key = false;
    let indexed_pk = source.indexes.iter().any(|index| index.origin == SchemaIndexOrigin::PrimaryKey);
    for col in &source.columns {
        let name = preview_text(&col.name, 100);
        if !valid_name(&col.name, dialect) || matches!(col.name.as_str(), "ctid" | "tableoid" | "xmin" | "xmax" | "cmin" | "cmax") {
            problems.push(tf("Column {} needs a different PostgreSQL name.", &[&name]));
            continue;
        }
        if col.kind != SchemaColumnKind::Normal {
            problems.push(tf("Generated or hidden column {} requires a manual definition.", &[&name]));
            continue;
        }
        let Some(kind) = database::sqlite_postgres_type(&col.declared_type) else {
            let declared = if col.declared_type.is_empty() { t("(none)").to_owned() } else { preview_text(&col.declared_type, 100) };
            problems.push(tf("Column {} has no transfer mapping for SQLite declaration {}.", &[&name, &declared]));
            continue;
        };
        let mut required = col.not_null;
        if let Some(order) = col.primary_key_order {
            required |= source.strict || source.without_rowid || (!indexed_pk && col.declared_type.eq_ignore_ascii_case("INTEGER"));
            nullable_key |= !required;
            key.push((order, quote(&col.name)));
        }
        columns.push(format!("  {} {kind}{}", quote(&col.name), if required { " NOT NULL" } else { "" }));
    }
    let mut notes = problems;
    let valid = notes.is_empty();
    if nullable_key {
        notes.push(t("The SQLite primary key permits NULL. The draft omits this key to preserve nullable rows.").to_owned());
    } else if key.len() > 32 {
        notes.push(t("The source primary key exceeds 32 columns and was omitted.").to_owned());
    } else if !key.is_empty() {
        key.sort_by_key(|(order, _)| *order);
        columns.push(format!("  PRIMARY KEY ({})", key.into_iter().map(|(_, name)| name).collect::<Vec<_>>().join(", ")));
    }
    let defaults = source.columns.iter().filter(|col| col.default_sql.is_some()).count();
    let indexes = source.indexes.iter().filter(|index| index.origin != SchemaIndexOrigin::PrimaryKey).count();
    if defaults + indexes + source.foreign_keys.len() + source.triggers.len() > 0 {
        notes.push(tf(
            "Omitted source definitions: {} defaults, {} indexes, {} foreign keys, {} triggers.",
            &[&defaults, &indexes, &source.foreign_keys.len(), &source.triggers.len()],
        ));
    }
    notes.push(t("Defaults, automatic IDs, CHECK and UNIQUE constraints, foreign keys, indexes, collations and triggers require separate review.").to_owned());
    let sql = valid.then(|| format!("CREATE TABLE {}.{} (\n{}\n);", quote(schema), quote(table), columns.join(",\n")));
    Preview { sql, notes }
}

impl Draft {
    fn new(source: &str, cx: &mut Context<DatabasePage>) -> Self {
        let mut field = |label, value: &str| {
            let input = cx.new(|cx| {
                let mut input = TextField::new(label, cx).with_tab_stop();
                input.set_text(value, cx);
                input
            });
            let watch = cx.observe(&input, |_, _, cx| cx.notify());
            (input, watch)
        };
        let (schema, schema_watch) = field(t("Target schema"), "public");
        let (table, table_watch) = field(t("Target table"), source);
        Self { schema, table, copy_focus: cx.focus_handle(), _watch: [schema_watch, table_watch] }
    }

    fn preview(&self, source: &SchemaRelation, cx: &App) -> Preview {
        preview(source, self.schema.read(cx).text(), self.table.read(cx).text())
    }

    pub(super) fn render(&self, source: &SchemaRelation, p: &Palette, cx: &App) -> AnyElement {
        let preview = self.preview(source, cx);
        let field = |id, label, input| div().flex().flex_col().gap(px(3.)).child(label).child(designer_field(id, label, input, p, cx));
        let description = preview.notes.join("\n");
        div()
            .id("sqlite-pg-draft-preview")
            .relative()
            .min_h_0()
            .flex_1()
            .overflow_y_scroll()
            .p(px(12.))
            .child(div().flex().flex_wrap().gap(px(10.)).child(field("sqlite-pg-draft-schema", t("Target schema"), &self.schema)).child(field(
                "sqlite-pg-draft-table",
                t("Target table"),
                &self.table,
            )))
            .child(
                div()
                    .py(px(8.))
                    .child(control(Control::text(t("Database Manager"), "sqlite-pg-draft-notes", accesskit::Role::Status, &description)))
                    .child(description),
            )
            .when_some(preview.sql, |body, sql| {
                body.child(
                    div()
                        .relative()
                        .font_family(ui::MONO_FONT)
                        .child(control(Control::text(t("Database Manager"), "sqlite-pg-draft-sql", accesskit::Role::Label, &sql)))
                        .child(sql),
                )
            })
            .into_any_element()
    }
}

impl DatabasePage {
    pub(super) fn draft_buttons(&self, p: &Palette, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let Some(Structure::Ready(ready)) = self.tabs.active().map(|tab| &tab.state.structure) else { return vec![] };
        if ready.show_diagram || ready.relation.virtual_table || ready.relation.relation.kind != RelationKind::Table {
            return vec![];
        }
        let label = if ready.draft.is_some() { t("Back to structure") } else { t("PostgreSQL table draft") };
        let mut buttons = vec![inspector_button("sqlite-pg-draft", label, &ready.draft_focus, ready.draft.is_some(), p, cx, |page, _, cx| {
            let Some(tab) = page.tabs.active().map(|tab| tab.id).and_then(|id| page.tabs.get_mut(id)) else { return };
            let Structure::Ready(ready) = &mut tab.state.structure else { return };
            if ready.draft.take().is_none() {
                ready.draft = Some(Draft::new(&ready.relation.relation.name, cx));
            }
            cx.notify();
        })];
        if let Some(draft) = &ready.draft
            && draft.preview(&ready.relation, cx).sql.is_some()
        {
            buttons.push(inspector_button("sqlite-pg-draft-copy", t("Copy SQL"), &draft.copy_focus, false, p, cx, |page, _, cx| {
                let Some(Structure::Ready(ready)) = page.tabs.active().map(|tab| &tab.state.structure) else { return };
                if let Some(sql) = ready.draft.as_ref().and_then(|draft| draft.preview(&ready.relation, cx).sql) {
                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(sql));
                    page.info = Some(t("Copied to clipboard.").into());
                    cx.notify();
                }
            }));
        }
        buttons
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sqlite_postgres_table_draft_preserves_key_semantics_and_reports_unmapped_columns() {
        let path = crate::qa_workbench_tests::fresh("sqlite-pg-draft").join("source.sqlite");
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch(
                r#"
            CREATE TABLE strict_key (a TEXT, b INTEGER, n BLOB DEFAULT X'00', r REAL CHECK(r>0), PRIMARY KEY (b,a)) STRICT;
            CREATE TABLE nullable_key (a TEXT NOT NULL, b INTEGER, PRIMARY KEY (b,a));
            CREATE TABLE descending (id INTEGER PRIMARY KEY DESC);
            CREATE TABLE incompatible (u, m NUMERIC, "ctid" TEXT, g TEXT GENERATED ALWAYS AS (m) STORED);
            CREATE TABLE quoted ("a""b" TEXT);
        "#,
            )
            .unwrap();
        let inventory = database::sqlite_schema(&path).unwrap();
        let table = |name| inventory.relations.iter().find(|relation| relation.relation.name == name).unwrap();
        let make = |name| preview(table(name), "dst", "copy");
        let strict = make("strict_key").sql.unwrap();
        assert!(strict.contains("\"b\" BIGINT NOT NULL"));
        assert!(strict.contains("PRIMARY KEY (\"b\", \"a\")"));
        assert!(strict.contains("\"n\" BYTEA,\n  \"r\" DOUBLE PRECISION,"));
        let nullable = make("nullable_key");
        assert_eq!(nullable.sql.unwrap(), "CREATE TABLE \"dst\".\"copy\" (\n  \"a\" TEXT NOT NULL,\n  \"b\" BIGINT\n);");
        assert_eq!(nullable.notes.len(), 2);
        assert_eq!(make("descending").sql.unwrap(), "CREATE TABLE \"dst\".\"copy\" (\n  \"id\" BIGINT\n);");
        let bad = make("incompatible");
        assert!(bad.sql.is_none());
        assert_eq!(bad.notes.len(), 5);
        assert!(preview(table("quoted"), "s\"", "t\"").sql.unwrap().contains("\"s\"\"\".\"t\"\"\" (\n  \"a\"\"b\" TEXT"));
        assert!(preview(table("quoted"), "", "target").sql.is_none());
        assert!(preview(table("quoted"), "schema", &"é".repeat(32)).sql.is_none());
    }
}
