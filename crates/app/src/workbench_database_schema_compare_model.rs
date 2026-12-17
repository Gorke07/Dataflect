//! Compare bounded native schema reports without connecting to either database.

use std::collections::{BTreeMap, BTreeSet};

use super::{
    Engine,
    driver::{
        SchemaSnapshot,
        schema::{Limitation, SchemaColumn, SchemaForeignKey, SchemaTable},
    },
};

const MAX_ROWS: usize = 750;
const MAX_RESULT_BYTES: usize = 512 * 1024;
const MAX_DETAIL_BYTES: usize = 4096;

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Comparison {
    pub(super) differences: Vec<Difference>,
    pub(super) source_objects: usize,
    pub(super) target_objects: usize,
    pub(super) source_complete: bool,
    pub(super) target_complete: bool,
    pub(super) total_differences: usize,
    pub(super) unavailable: usize,
    pub(super) omitted: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Difference {
    pub(super) object: String,
    pub(super) section: Section,
    pub(super) name: String,
    pub(super) kind: Kind,
    pub(super) source: Option<Detail>,
    pub(super) target: Option<Detail>,
    pub(super) migration: Migration,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Section {
    Object,
    Column,
    ColumnOrder,
    ForeignKey,
    Definition,
    Constraint,
    Index,
    Trigger,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    SourceOnly,
    TargetOnly,
    Changed,
    Unavailable,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Detail {
    Text(String),
    DefinitionPresent,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Migration {
    Manual,
    InsufficientMetadata,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CompareError {
    EngineMismatch,
    AmbiguousIdentity,
}

pub(super) fn compare(source: &SchemaSnapshot, target: &SchemaSnapshot) -> Result<Comparison, CompareError> {
    if source.engine != target.engine {
        return Err(CompareError::EngineMismatch);
    }
    let mut output = Output {
        comparison: Comparison {
            differences: Vec::new(),
            source_objects: source.tables.len(),
            target_objects: target.tables.len(),
            source_complete: source.is_complete(),
            target_complete: target.is_complete(),
            total_differences: 0,
            unavailable: 0,
            omitted: 0,
        },
        bytes: 0,
    };
    let left = tables(source)?;
    let right = tables(target)?;
    output.coverage("", Section::Object, source.scope_complete, target.scope_complete);
    for (object, before, after) in pairs(&left, &right) {
        match (before, after) {
            (Some(before), Some(after)) if before.object.kind == after.object.kind => {
                compare_table(&mut output, object, source, before, target, after);
            }
            (before, after) => {
                let known = (before.is_some() || source.scope_complete) && (after.is_some() || target.scope_complete);
                output.add(
                    object,
                    Section::Object,
                    "",
                    known_kind(known, before.is_some(), after.is_some()),
                    before.map(|table| Detail::Text(table.object.kind.clone())),
                    after.map(|table| Detail::Text(table.object.kind.clone())),
                );
            }
        }
    }
    Ok(output.comparison)
}

fn tables(snapshot: &SchemaSnapshot) -> Result<BTreeMap<&str, &SchemaTable>, CompareError> {
    let tables = snapshot.tables.iter().map(|table| (table.object.name.as_str(), table)).collect::<BTreeMap<_, _>>();
    if tables.len() != snapshot.tables.len() {
        return Err(CompareError::AmbiguousIdentity);
    }
    Ok(tables)
}

fn pairs<'a, V>(source: &'a BTreeMap<&'a str, V>, target: &'a BTreeMap<&'a str, V>) -> impl Iterator<Item = (&'a str, Option<&'a V>, Option<&'a V>)> {
    let keys = source.keys().chain(target.keys()).copied().collect::<BTreeSet<_>>();
    keys.into_iter().map(|key| (key, source.get(key), target.get(key)))
}

struct Output {
    comparison: Comparison,
    bytes: usize,
}

impl Output {
    fn add(&mut self, object: &str, section: Section, name: &str, kind: Kind, source: Option<Detail>, target: Option<Detail>) {
        let comparison = &mut self.comparison;
        let migration = if kind == Kind::Unavailable {
            comparison.unavailable += 1;
            Migration::InsufficientMetadata
        } else {
            comparison.total_differences += 1;
            Migration::Manual
        };
        let bytes = object.len() + name.len() + detail_bytes(source.as_ref()) + detail_bytes(target.as_ref());
        if comparison.differences.len() == MAX_ROWS || self.bytes + bytes > MAX_RESULT_BYTES {
            comparison.omitted += 1;
            return;
        }
        self.bytes += bytes;
        comparison.differences.push(Difference { object: object.to_owned(), section, name: name.to_owned(), kind, source, target, migration });
    }

    fn coverage(&mut self, object: &str, section: Section, source: bool, target: bool) -> bool {
        if !(source && target) {
            let available = || Detail::Text("Metadata available".into());
            self.add(object, section, "", Kind::Unavailable, source.then(available), target.then(available));
        }
        source && target
    }
}

fn detail_bytes(detail: Option<&Detail>) -> usize {
    match detail {
        Some(Detail::Text(text)) => text.len(),
        _ => 0,
    }
}

fn known_kind(known: bool, source: bool, target: bool) -> Kind {
    if !known {
        Kind::Unavailable
    } else {
        match (source, target) {
            (true, false) => Kind::SourceOnly,
            (false, true) => Kind::TargetOnly,
            _ => Kind::Changed,
        }
    }
}

fn compare_table(output: &mut Output, object: &str, source: &SchemaSnapshot, before: &SchemaTable, target: &SchemaSnapshot, after: &SchemaTable) {
    let usable = |table: &SchemaTable, part| !table.limitations.contains(&part);
    if output.coverage(object, Section::Column, usable(before, Limitation::Columns), usable(after, Limitation::Columns)) {
        compare_columns(output, object, &before.columns, &after.columns);
    }
    let source_keys = usable(before, Limitation::ForeignKeys) && !source.relationships_limited;
    let target_keys = usable(after, Limitation::ForeignKeys) && !target.relationships_limited;
    if output.coverage(object, Section::ForeignKey, source_keys, target_keys) {
        compare_foreign_keys(output, object, source.schema_name.as_str(), before, target.schema_name.as_str(), after);
    }
    let definition_known =
        |table: &SchemaTable| usable(table, Limitation::Definitions) && table.facets.get("object definition").is_some_and(|hash| !hash.is_empty());
    let definitions = output.coverage(object, Section::Definition, definition_known(before), definition_known(after));
    let constraints = output.coverage(
        object,
        Section::Constraint,
        usable(before, Limitation::Definitions) && (source.engine != Engine::Postgres || source_keys),
        usable(after, Limitation::Definitions) && (target.engine != Engine::Postgres || target_keys),
    );
    let indexes = output.coverage(object, Section::Index, usable(before, Limitation::Indexes), usable(after, Limitation::Indexes));
    let triggers = output.coverage(object, Section::Trigger, usable(before, Limitation::Triggers), usable(after, Limitation::Triggers));
    let left = before.facets.iter().map(|(key, value)| (key.as_str(), value)).collect::<BTreeMap<_, _>>();
    let right = after.facets.iter().map(|(key, value)| (key.as_str(), value)).collect::<BTreeMap<_, _>>();
    for (facet, before, after) in pairs(&left, &right) {
        let (section, name) = facet_name(source.engine, facet);
        let available = match section {
            Section::Constraint => constraints,
            Section::Index => indexes,
            Section::Trigger => triggers,
            _ => definitions,
        };
        if !available {
            continue;
        }
        let left_known = before.is_none_or(|hash| !hash.is_empty());
        let right_known = after.is_none_or(|hash| !hash.is_empty());
        if left_known && right_known && before == after {
            continue;
        }
        let describe = |hash: Option<&&String>| hash.filter(|hash| !hash.is_empty()).map(|_| Detail::DefinitionPresent);
        output.add(object, section, &name, known_kind(left_known && right_known, before.is_some(), after.is_some()), describe(before), describe(after));
    }
}

fn compare_columns(output: &mut Output, object: &str, source: &[SchemaColumn], target: &[SchemaColumn]) {
    let left = column_index(source);
    let right = column_index(target);
    for (name, before, after) in pairs(&left, &right) {
        if before != after {
            output.add(
                object,
                Section::Column,
                name,
                known_kind(true, before.is_some(), after.is_some()),
                before.map(|column| column_detail(column)),
                after.map(|column| column_detail(column)),
            );
        }
    }
    let shared = |items: &[SchemaColumn]| {
        items
            .iter()
            .filter(|column| left.contains_key(column.name.as_str()) && right.contains_key(column.name.as_str()))
            .map(|column| column.name.clone())
            .collect::<Vec<_>>()
    };
    let old_order = shared(source);
    let new_order = shared(target);
    if old_order != new_order {
        let order_text = |names: Vec<String>| Detail::Text(clipped(&names.into_iter().map(|name| format!("{name:?}")).collect::<Vec<_>>().join(", ")));
        output.add(object, Section::ColumnOrder, "", Kind::Changed, Some(order_text(old_order)), Some(order_text(new_order)));
    }
}

fn column_index(columns: &[SchemaColumn]) -> BTreeMap<&str, &SchemaColumn> {
    columns.iter().map(|column| (column.name.as_str(), column)).collect()
}

fn column_detail(column: &SchemaColumn) -> Detail {
    let mut details = vec![column.data_type.clone(), if column.nullable { "Nullable".into() } else { "NOT NULL".into() }];
    details.push(column.default.as_ref().map_or_else(|| "No default".into(), |default| format!("DEFAULT {default}")));
    if column.primary_key > 0 {
        details.push(format!("Primary key {}", column.primary_key));
    }
    if !column.options.is_empty() {
        details.push(format!("Options {}", column.options));
    }
    Detail::Text(clipped(&details.join("\n")))
}

fn compare_foreign_keys(output: &mut Output, object: &str, source_schema: &str, source: &SchemaTable, target_schema: &str, target: &SchemaTable) {
    let left = source.foreign_keys.iter().map(|key| (key.name.as_str(), key)).collect::<BTreeMap<_, _>>();
    let right = target.foreign_keys.iter().map(|key| (key.name.as_str(), key)).collect::<BTreeMap<_, _>>();
    for (name, before, after) in pairs(&left, &right) {
        if before.zip(after).is_some_and(|(before, after)| same_foreign_key(source_schema, before, target_schema, after)) {
            continue;
        }
        output.add(
            object,
            Section::ForeignKey,
            name,
            known_kind(true, before.is_some(), after.is_some()),
            before.map(|key| foreign_key_detail(key)),
            after.map(|key| foreign_key_detail(key)),
        );
    }
}

fn same_foreign_key(source_schema: &str, before: &SchemaForeignKey, target_schema: &str, after: &SchemaForeignKey) -> bool {
    let source_local = before.target_schema == source_schema;
    let target_local = after.target_schema == target_schema;
    source_local == target_local
        && (source_local || before.target_schema == after.target_schema)
        && before.target_name == after.target_name
        && before.columns == after.columns
        && before.on_delete == after.on_delete
        && before.on_update == after.on_update
        && before.match_type == after.match_type
}

fn foreign_key_detail(key: &SchemaForeignKey) -> Detail {
    let from = key.columns.iter().map(|pair| format!("{:?}", pair.from)).collect::<Vec<_>>().join(", ");
    let to = key.columns.iter().filter_map(|pair| pair.to.as_ref()).map(|name| format!("{name:?}")).collect::<Vec<_>>().join(", ");
    Detail::Text(clipped(&format!(
        "({from}) → {:?}.{:?} ({to})\nON UPDATE {}\nON DELETE {}\nMATCH {}",
        key.target_schema, key.target_name, key.on_update, key.on_delete, key.match_type,
    )))
}

fn facet_name(engine: Engine, key: &str) -> (Section, String) {
    if key == "object definition" {
        return (Section::Definition, String::new());
    }
    let categories = [("constraint ", Section::Constraint), ("check ", Section::Constraint), ("index ", Section::Index), ("trigger ", Section::Trigger)];
    for (prefix, category) in categories {
        if let Some(name) = key.strip_prefix(prefix) {
            if category == Section::Index
                && engine == Engine::Mysql
                && let Ok((name, position)) = serde_json::from_str::<(String, usize)>(name)
            {
                return (category, format!("{name} · {position}"));
            }
            return (category, name.to_owned());
        }
    }
    (Section::Definition, key.to_owned())
}

fn clipped(text: &str) -> String {
    if text.len() <= MAX_DETAIL_BYTES {
        return text.to_owned();
    }
    let mut end = MAX_DETAIL_BYTES - '…'.len_utf8();
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn table(schema: &str, name: &str) -> Value {
        json!({
            "object":{"schema":schema,"name":name,"kind":"table"},
            "columns":[
                {"name":"id","type":"bigint","nullable":false,"default":null,"primary_key":1,"options":""},
                {"name":"tag","type":"text","nullable":true,"default":null,"primary_key":0,"options":""}
            ],
            "facets":{"object definition":"a".repeat(64)},
            "foreign_keys":[{"name":"parent","target_schema":schema,"target_name":"parent","columns":[{"from":"id","to":"id"}],
                "on_update":"NO ACTION","on_delete":"CASCADE","match":"SIMPLE"}]
        })
    }

    fn snapshot(schema: &str, tables: Vec<Value>, known: bool) -> SchemaSnapshot {
        serde_json::from_value(json!({"engine":"postgres","schema_name":schema,"namespaces":[schema],"scope_complete":known,"tables":tables})).unwrap()
    }

    #[test]
    fn schema_mapping_matches_only_references_inside_the_selected_scopes() {
        let reference = snapshot("Desired", vec![table("Desired", "Inventory")], true);
        let mut destination = table("Current", "Inventory");
        let equal = compare(&reference, &snapshot("Current", vec![destination.clone()], true)).unwrap();
        assert!(equal.differences.is_empty());
        destination["foreign_keys"][0]["target_schema"] = json!("External");
        let changed = compare(&reference, &snapshot("Current", vec![destination], true)).unwrap();
        assert_eq!(changed.total_differences, 1);
        assert_eq!(changed.differences[0].section, Section::ForeignKey);
        assert_eq!(changed.differences[0].migration, Migration::Manual);
    }

    #[test]
    fn hidden_object_and_section_are_not_reported_as_missing() {
        let left = table("source", "items");
        let mut right = table("target", "items");
        right["foreign_keys"] = json!([]);
        right["limitations"] = json!(["foreign_keys"]);
        let source = snapshot("source", vec![left, table("source", "hidden_on_target")], true);
        let target = snapshot("target", vec![right], false);
        let report = compare(&source, &target).unwrap();
        assert_eq!(report.total_differences, 0);
        assert!(!report.target_complete);
        assert!(report.differences.iter().any(|entry| entry.object == "hidden_on_target" && entry.kind == Kind::Unavailable));
        assert!(report.differences.iter().any(|entry| entry.section == Section::ForeignKey && entry.migration == Migration::InsufficientMetadata));
    }

    #[test]
    fn exact_case_order_and_definition_changes_remain_separate() {
        let mut right = table("current", "items");
        right["columns"].as_array_mut().unwrap().reverse();
        right["facets"]["object definition"] = json!("b".repeat(64));
        let desired = snapshot("desired", vec![table("desired", "items"), table("desired", "Case")], true);
        let current = snapshot("current", vec![right, table("current", "case")], true);
        let report = compare(&desired, &current).unwrap();
        assert_eq!(report.total_differences, 4);
        assert!(report.differences.iter().any(|entry| entry.object == "Case" && entry.kind == Kind::SourceOnly));
        assert!(report.differences.iter().any(|entry| entry.object == "case" && entry.kind == Kind::TargetOnly));
        assert!(report.differences.iter().any(|entry| entry.section == Section::ColumnOrder));
        let definition = report.differences.iter().find(|entry| entry.section == Section::Definition).unwrap();
        assert_eq!((definition.source.as_ref(), definition.target.as_ref()), (Some(&Detail::DefinitionPresent), Some(&Detail::DefinitionPresent)));
    }

    #[test]
    fn oversized_diff_counts_unshown_entries_and_caps_retained_details() {
        let source = snapshot("desired", (0..=MAX_ROWS).map(|i| table("desired", &format!("t{i:04}"))).collect(), true);
        let target = snapshot("current", vec![], true);
        let report = compare(&source, &target).unwrap();
        assert_eq!(report.differences.len(), MAX_ROWS);
        assert_eq!(report.total_differences, MAX_ROWS + 1);
        assert_eq!(report.omitted, 1);
        assert!(clipped(&"é".repeat(MAX_DETAIL_BYTES)).len() <= MAX_DETAIL_BYTES);
    }
}
