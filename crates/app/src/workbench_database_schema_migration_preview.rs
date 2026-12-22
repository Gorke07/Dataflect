//! Build a reviewable source-to-target script from verified additive changes.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use super::{
    Engine,
    driver::{
        MigrationStep, SchemaSnapshot,
        schema::{AppendColumn, AppendType, SchemaColumn, SchemaTable},
        sql_server::valid_sql_server_identifier,
    },
    t,
};

const MAX_STATEMENTS: usize = 128;
pub(super) const MAX_MYSQL_APPLY_TABLES: usize = 8;
const MAX_SQL_BYTES: usize = 60 * 1024;
const MAX_MANUAL_ROWS: usize = 750;
const POSTGRES_SCRIPT_START: &str = "BEGIN;\n";
const POSTGRES_SCRIPT_END: &str = "\n\nCOMMIT;";
const POSTGRES_INDEX_SETUP: &str = "SET LOCAL default_tablespace = '';\n";
const POSTGRES_MAX_IDENTIFIER_BYTES: usize = 63;

#[derive(Debug, PartialEq, Eq)]
pub(super) struct MigrationPreview {
    pub(super) engine: Engine,
    schema: String,
    pub(super) statements: Vec<Statement>,
    pub(super) manual: Vec<Manual>,
    pub(super) omitted: usize,
    apply_scope_complete: bool,
}

impl MigrationPreview {
    /// The reviewable script as one PostgreSQL or SQL Server transaction or ordered MySQL table groups.
    pub(super) fn apply_groups(&self) -> Option<Vec<Vec<MigrationStep>>> {
        self.apply_groups_for(&|_| true)
    }

    pub(super) fn apply_groups_for(&self, included: &impl Fn(&Statement) -> bool) -> Option<Vec<Vec<MigrationStep>>> {
        let selected = self.statements.iter().filter(|statement| included(statement));
        if !self.apply_scope_complete || !MigrationStep::valid_count(selected.clone().count()) {
            return None;
        }
        if matches!(self.engine, Engine::Postgres | Engine::SqlServer) {
            let steps = selected.map(|statement| statement.apply.clone()).collect::<Option<Vec<_>>>()?;
            return MigrationStep::valid_batch(self.engine, &steps).then_some(vec![steps]);
        }

        let mut groups: Vec<Vec<MigrationStep>> = Vec::new();
        let mut tables = BTreeSet::new();
        for statement in selected {
            let step = statement.apply.as_ref()?;
            if let Some(group) = groups.last_mut().filter(|group| group[0].table == step.table) {
                group.push(step.clone());
            } else {
                if groups.len() == MAX_MYSQL_APPLY_TABLES || !tables.insert(step.table.to_ascii_lowercase()) {
                    return None;
                }
                groups.push(vec![step.clone()]);
            }
        }
        groups.iter().all(|group| MigrationStep::mysql_instant_statement(group, &self.schema).is_some()).then_some(groups)
    }

    pub(super) fn sql(&self) -> String {
        self.sql_for(&|_| true)
    }

    pub(super) fn sql_for(&self, included: &impl Fn(&Statement) -> bool) -> String {
        if self.engine == Engine::Mysql
            && let Some(groups) = self.apply_groups_for(included)
            && let Some(statements) = groups.iter().map(|group| MigrationStep::mysql_instant_statement(group, &self.schema)).collect::<Option<Vec<_>>>()
        {
            return statements.join("\n");
        }
        let selected = self.statements.iter().filter(|statement| included(statement));
        let body = selected.clone().map(|statement| statement.sql.as_str()).collect::<Vec<_>>().join("\n");
        if self.engine == Engine::Postgres && !body.is_empty() {
            let setup = if selected.clone().any(|statement| statement.index.is_some()) { POSTGRES_INDEX_SETUP } else { "" };
            postgres_script(&body, setup)
        } else {
            body
        }
    }

    fn manual(&mut self, table: &str, reason: ManualReason) {
        if self.manual.len() == MAX_MANUAL_ROWS {
            self.omitted += 1;
        } else {
            self.manual.push(Manual { table: table.to_owned(), reason });
        }
    }
}

pub(super) fn postgres_column_script(statements: &[String]) -> String {
    postgres_script(&statements.join("\n"), "")
}

fn postgres_script(body: &str, setup: &str) -> String {
    format!("{POSTGRES_SCRIPT_START}{setup}\n{body}{POSTGRES_SCRIPT_END}")
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Statement {
    pub(super) table: String,
    pub(super) column: String,
    pub(super) index: Option<String>,
    pub(super) additional_indexes: Vec<String>,
    pub(super) backfill_default: Option<i64>,
    pub(super) sql: String,
    apply: Option<MigrationStep>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Manual {
    pub(super) table: String,
    pub(super) reason: ManualReason,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ManualReason {
    ScopeIncomplete,
    ObjectOnly,
    ObjectKind,
    IncompleteMetadata,
    ColumnChanges,
    OtherChanges,
    AppendProofUnavailable,
    UnsupportedColumn,
    IndexNameCollision,
    PreviewLimit,
}

impl ManualReason {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::ScopeIncomplete => t("Schema visibility is incomplete. Other objects may require review."),
            Self::ObjectOnly => t("Review object creation or removal and its dependencies."),
            Self::ObjectKind => t("Review the change in object type."),
            Self::IncompleteMetadata => t("Metadata for this object is incomplete."),
            Self::ColumnChanges => t("Review removed, reordered, or changed columns."),
            Self::OtherChanges => t("Review other changed definitions or foreign keys."),
            Self::AppendProofUnavailable => t("The catalogs do not verify a standalone column append for this table."),
            Self::UnsupportedColumn => t("Review the new columns' identifiers, data types, or attributes."),
            Self::IndexNameCollision => t("A required index name is already in use on the target."),
            Self::PreviewLimit => t("This table's statements exceed the SQL preview limit."),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MigrationError {
    EngineMismatch,
    AmbiguousIdentity,
}

pub(super) fn preview(desired: &SchemaSnapshot, current: &SchemaSnapshot) -> Result<MigrationPreview, MigrationError> {
    if desired.engine != current.engine {
        return Err(MigrationError::EngineMismatch);
    }
    let apply_scope_complete = desired.scope_complete && current.scope_complete && !desired.relationships_limited && !current.relationships_limited;
    let mut result = MigrationPreview {
        engine: current.engine,
        schema: current.schema_name.clone(),
        statements: Vec::new(),
        manual: Vec::new(),
        omitted: 0,
        apply_scope_complete,
    };
    if !desired.scope_complete || !current.scope_complete {
        result.manual("", ManualReason::ScopeIncomplete);
    }
    let desired_tables = tables(desired)?;
    let current_tables = tables(current)?;
    let names = desired_tables.keys().chain(current_tables.keys()).copied().collect::<BTreeSet<_>>();
    let mut sql_bytes = if current.engine == Engine::Postgres { POSTGRES_SCRIPT_START.len() + 1 + POSTGRES_SCRIPT_END.len() } else { 0 };
    let mut has_index = false;
    for table in names {
        let (Some(source), Some(target)) = (desired_tables.get(table), current_tables.get(table)) else {
            result.manual(table, ManualReason::ObjectOnly);
            continue;
        };
        let context = TablePair { desired, current, source, target };
        match context.statements() {
            Ok(statements) => {
                let adds_index = statements.iter().any(|statement| statement.index.is_some());
                let setup_bytes = if !has_index && adds_index { POSTGRES_INDEX_SETUP.len() } else { 0 };
                let extra = setup_bytes + statements.iter().map(|statement| statement.sql.len() + 1).sum::<usize>();
                if result.statements.len() + statements.len() > MAX_STATEMENTS || sql_bytes + extra > MAX_SQL_BYTES {
                    result.manual(table, ManualReason::PreviewLimit);
                } else {
                    sql_bytes += extra;
                    has_index |= adds_index;
                    result.statements.extend(statements);
                }
            }
            Err(reason) => result.manual(table, reason),
        }
    }
    Ok(result)
}

fn tables(snapshot: &SchemaSnapshot) -> Result<BTreeMap<&str, &SchemaTable>, MigrationError> {
    let tables = snapshot.tables.iter().map(|table| (table.object.name.as_str(), table)).collect::<BTreeMap<_, _>>();
    if tables.len() != snapshot.tables.len() || tables.values().any(|table| table.object.schema != snapshot.schema_name) {
        return Err(MigrationError::AmbiguousIdentity);
    }
    Ok(tables)
}

struct TablePair<'a> {
    desired: &'a SchemaSnapshot,
    current: &'a SchemaSnapshot,
    source: &'a SchemaTable,
    target: &'a SchemaTable,
}

impl TablePair<'_> {
    fn statements(&self) -> Result<Vec<Statement>, ManualReason> {
        let Self { desired, current, source, target } = *self;
        if source.object.kind != target.object.kind {
            return Err(ManualReason::ObjectKind);
        }
        if !source.is_complete() || !target.is_complete() || desired.relationships_limited || current.relationships_limited {
            return Err(ManualReason::IncompleteMetadata);
        }
        let equal_keys = equal_foreign_keys(desired, current, source, target);
        if source.columns == target.columns && source.facets == target.facets && equal_keys {
            return if source.migration_append == target.migration_append && source.migration_indexes == target.migration_indexes {
                Ok(Vec::new())
            } else {
                Err(ManualReason::OtherChanges)
            };
        }
        if source.object.kind != "table" {
            return Err(ManualReason::OtherChanges);
        }
        if source.columns == target.columns && equal_keys {
            return match current.engine {
                Engine::Postgres => self.postgres_index_statements(),
                Engine::Mysql => self.mysql_index_statement(),
                Engine::SqlServer | Engine::Cockroach | Engine::ClickHouse | Engine::DuckDb | Engine::Redis | Engine::MongoDb => {
                    Err(ManualReason::OtherChanges)
                }
            };
        }
        if !source.columns.starts_with(&target.columns) {
            return Err(ManualReason::ColumnChanges);
        }
        let added = &source.columns[target.columns.len()..];
        if added.is_empty() || !equal_keys {
            return Err(ManualReason::OtherChanges);
        }
        let engine = current.engine;
        let (Some(source_proof), Some(target_proof)) = (&source.migration_append, &target.migration_append) else {
            return Err(ManualReason::AppendProofUnavailable);
        };
        if source_proof.structure != target_proof.structure || !self.equal_existing_declarations() {
            return Err(ManualReason::OtherChanges);
        }
        let new_proofs = &source_proof.columns[target.columns.len()..];
        if !equal_append_facets(engine, source, target, new_proofs) {
            return Err(ManualReason::OtherChanges);
        }
        let schema = quote_identifier(engine, &current.schema_name).ok_or(ManualReason::UnsupportedColumn)?;
        let table_name = &target.object.name;
        let table = quote_identifier(engine, table_name).ok_or(ManualReason::UnsupportedColumn)?;
        let only = if engine == Engine::Postgres { "ONLY " } else { "" };
        // T-SQL has no COLUMN keyword in ADD and states the nullability that the driver adds.
        let add = if engine == Engine::SqlServer { "ADD" } else { "ADD COLUMN" };
        let nullable = match engine {
            Engine::Postgres => "",
            Engine::Mysql => " NULL DEFAULT NULL",
            Engine::SqlServer => " NULL",
            Engine::Cockroach | Engine::ClickHouse | Engine::DuckDb | Engine::Redis | Engine::MongoDb => return Err(ManualReason::OtherChanges),
        };
        let witnesses = MigrationStep::valid_count(added.len()).then(|| (source_proof.witness(), target_proof.witness()));
        added
            .iter()
            .zip(new_proofs)
            .map(|(column, proof)| {
                if proof.name != column.name {
                    return Err(ManualReason::AppendProofUnavailable);
                }
                let kind = proof.add_type.ok_or(ManualReason::UnsupportedColumn)?;
                let backfill_default =
                    if proof.add_default.is_some() { Some(proof.signed_default(engine, column).ok_or(ManualReason::UnsupportedColumn)?) } else { None };
                let (data_type, attributes) = match backfill_default {
                    Some(value) => (kind.sql_for(engine, &column.data_type), Cow::Owned(format!(" NOT NULL DEFAULT {value}"))),
                    None => (nullable_type(engine, column, kind), Cow::Borrowed(nullable)),
                };
                let data_type = data_type.ok_or(ManualReason::UnsupportedColumn)?;
                let name = quote_identifier(engine, &column.name).ok_or(ManualReason::UnsupportedColumn)?;
                let sql = format!("ALTER TABLE {only}{schema}.{table} {add} {name} {data_type}{attributes};");
                let apply = witnesses
                    .as_ref()
                    .filter(|_| match engine {
                        Engine::Postgres => true,
                        Engine::Mysql => kind == AppendType::MysqlInteger && backfill_default.is_none(),
                        Engine::SqlServer => backfill_default.is_none(),
                        Engine::Cockroach | Engine::ClickHouse | Engine::DuckDb | Engine::Redis | Engine::MongoDb => false,
                    })
                    .map(|(source_witness, target_witness)| MigrationStep {
                        table: table_name.clone(),
                        column: column.name.clone(),
                        add_type: kind,
                        data_type: if engine == Engine::Mysql { "int".to_owned() } else { column.data_type.clone() },
                        add_default: backfill_default.map(|default| default.to_string()),
                        source_witness: source_witness.clone(),
                        target_witness: target_witness.clone(),
                    })
                    .filter(|step| match engine {
                        Engine::Postgres => true,
                        Engine::Mysql => step.sql(engine, &current.schema_name).is_some(),
                        // The review compares the driver's statements with these byte for byte.
                        Engine::SqlServer => step.sql(engine, &current.schema_name).as_ref() == Some(&sql),
                        Engine::Cockroach | Engine::ClickHouse | Engine::DuckDb | Engine::Redis | Engine::MongoDb => false,
                    });
                Ok(Statement {
                    table: table_name.clone(),
                    column: column.name.clone(),
                    index: None,
                    additional_indexes: Vec::new(),
                    backfill_default,
                    sql,
                    apply,
                })
            })
            .collect()
    }

    fn equal_existing_declarations(&self) -> bool {
        self.source.migration_append.as_ref().zip(self.target.migration_append.as_ref()).is_some_and(|(source, target)| {
            source.columns.len() == self.source.columns.len()
                && target.columns.len() == self.target.columns.len()
                && source.columns.iter().zip(&target.columns).all(|(left, right)| left.name == right.name && left.declaration == right.declaration)
        })
    }

    fn postgres_index_statements(&self) -> Result<Vec<Statement>, ManualReason> {
        let Self { desired, current, source, target } = *self;
        let (Some(desired_names), Some(current_names)) = (&desired.migration_relation_names, &current.migration_relation_names) else {
            return Err(ManualReason::OtherChanges);
        };
        let (Some(desired_proof), Some(current_proof)) = (&source.migration_indexes, &target.migration_indexes) else {
            return Err(ManualReason::OtherChanges);
        };
        if !desired.scope_complete
            || !current.scope_complete
            || desired_proof.structure != current_proof.structure
            || !self.equal_existing_declarations()
            || !target.facets.iter().all(|(name, hash)| source.facets.get(name) == Some(hash))
        {
            return Err(ManualReason::OtherChanges);
        }
        let indexes: BTreeMap<_, _> = desired_proof.indexes.iter().map(|index| (index.name.as_str(), index)).collect();
        let table_columns = target.columns.iter().map(|column| column.name.as_str()).collect::<BTreeSet<_>>();
        let schema = quote_identifier(Engine::Postgres, &current.schema_name).ok_or(ManualReason::OtherChanges)?;
        let table = quote_identifier(Engine::Postgres, &target.object.name).ok_or(ManualReason::OtherChanges)?;
        let statements: Vec<_> = source
            .facets
            .keys()
            .filter(|facet| !target.facets.contains_key(*facet))
            .map(|facet| {
                let name = facet.strip_prefix("index ").ok_or(ManualReason::OtherChanges)?;
                let index = indexes.get(name).ok_or(ManualReason::OtherChanges)?;
                if name.len() > POSTGRES_MAX_IDENTIFIER_BYTES || desired_names.binary_search(&index.name).is_err() || !index.valid_columns(&table_columns) {
                    return Err(ManualReason::OtherChanges);
                }
                if current_names.binary_search(&index.name).is_ok() {
                    return Err(ManualReason::IndexNameCollision);
                }
                let quoted = quote_identifier(Engine::Postgres, name).ok_or(ManualReason::OtherChanges)?;
                let columns = index
                    .columns
                    .iter()
                    .map(|name| quote_identifier(Engine::Postgres, name))
                    .collect::<Option<Vec<_>>>()
                    .ok_or(ManualReason::OtherChanges)?
                    .join(", ");
                Ok(Statement {
                    table: target.object.name.clone(),
                    column: String::new(),
                    index: Some(index.name.clone()),
                    additional_indexes: Vec::new(),
                    backfill_default: None,
                    sql: format!("CREATE INDEX {quoted} ON {schema}.{table} USING btree ({columns});"),
                    apply: None,
                })
            })
            .collect::<Result<_, _>>()?;
        if statements.is_empty() { Err(ManualReason::OtherChanges) } else { Ok(statements) }
    }

    fn mysql_index_statement(&self) -> Result<Vec<Statement>, ManualReason> {
        let Self { desired, current, source, target } = *self;
        let (Some(desired_proof), Some(current_proof)) = (&source.migration_indexes, &target.migration_indexes) else {
            return Err(ManualReason::OtherChanges);
        };
        let (Some(desired_definitions), Some(current_definitions)) = (&desired_proof.definitions, &current_proof.definitions) else {
            return Err(ManualReason::OtherChanges);
        };
        if !desired.scope_complete
            || !current.scope_complete
            || desired.migration_relation_names.is_some()
            || current.migration_relation_names.is_some()
            || desired_proof.structure != current_proof.structure
            || !self.equal_existing_declarations()
            || !equal_mysql_non_index_facets(source, target)
        {
            return Err(ManualReason::OtherChanges);
        }
        let desired_facets = desired_proof.mysql_facets(source).ok_or(ManualReason::OtherChanges)?;
        let current_facets = current_proof.mysql_facets(target).ok_or(ManualReason::OtherChanges)?;
        let added = || desired_facets.keys().filter(|name| !current_facets.contains_key(*name));
        let occupied = current_facets.keys().map(|name| name.to_ascii_lowercase()).collect::<BTreeSet<_>>();
        if added().any(|name| occupied.contains(&name.to_ascii_lowercase())) {
            return Err(ManualReason::IndexNameCollision);
        }
        if !current_definitions.iter().all(|(name, hash)| desired_definitions.get(name) == Some(hash))
            || !current_facets.iter().all(|(name, positions)| desired_facets.get(name) == Some(positions))
        {
            return Err(ManualReason::OtherChanges);
        }
        let indexes: BTreeMap<_, _> = desired_proof.indexes.iter().map(|index| (index.name.as_str(), index)).collect();
        let table_columns = target.columns.iter().map(|column| column.name.as_str()).collect::<BTreeSet<_>>();
        let mut clauses = Vec::new();
        let mut names = Vec::new();
        for name in added() {
            let index = indexes.get(name.as_str()).ok_or(ManualReason::OtherChanges)?;
            if !index.valid_columns(&table_columns) {
                return Err(ManualReason::OtherChanges);
            }
            let quoted_name = quote_identifier(Engine::Mysql, name).ok_or(ManualReason::OtherChanges)?;
            let columns = index
                .columns
                .iter()
                .map(|name| quote_identifier(Engine::Mysql, name))
                .collect::<Option<Vec<_>>>()
                .ok_or(ManualReason::OtherChanges)?
                .join(", ");
            clauses.push(format!("ADD INDEX {quoted_name} ({columns})"));
            names.push(name.clone());
        }
        let mut names = names.into_iter();
        let index = names.next().ok_or(ManualReason::OtherChanges)?;
        let schema = quote_identifier(Engine::Mysql, &current.schema_name).ok_or(ManualReason::OtherChanges)?;
        let table = quote_identifier(Engine::Mysql, &target.object.name).ok_or(ManualReason::OtherChanges)?;
        Ok(vec![Statement {
            table: target.object.name.clone(),
            column: String::new(),
            index: Some(index),
            additional_indexes: names.collect(),
            backfill_default: None,
            sql: format!("ALTER TABLE {schema}.{table} {};", clauses.join(", ")),
            apply: None,
        }])
    }
}

fn equal_mysql_non_index_facets(source: &SchemaTable, target: &SchemaTable) -> bool {
    // The full SHOW CREATE fingerprint includes the new indexes. The exact
    // non-index structure hash and separately audited raw keys replace it here.
    let relevant = |(key, _): &(&String, &String)| key.as_str() != "object definition" && !key.starts_with("index ");
    source.facets.iter().filter(relevant).eq(target.facets.iter().filter(relevant))
}

fn equal_append_facets(engine: Engine, source: &SchemaTable, target: &SchemaTable, added: &[AppendColumn]) -> bool {
    if engine == Engine::Postgres {
        let mut new_constraints = BTreeSet::new();
        for proof in added.iter().filter(|proof| proof.add_default_constraint.is_some()) {
            let Some(facet) = proof.default_constraint_facet(engine, source) else { return false };
            if !new_constraints.insert(facet) {
                return false;
            }
        }
        return source.facets.iter().filter(|(key, _)| !new_constraints.contains(*key)).eq(&target.facets);
    }
    if engine == Engine::SqlServer {
        // The driver adds no default constraint and compares every facet, the table definition included.
        return added.iter().all(|proof| proof.add_default_constraint.is_none()) && source.facets == target.facets;
    }
    // The MySQL SHOW CREATE TABLE hash includes appended columns. The separate
    // structure and declaration proofs still have to match.
    let non_definition = |(key, _): &(&String, &String)| key.as_str() != "object definition";
    added.iter().all(|proof| proof.add_default_constraint.is_none())
        && source.facets.iter().filter(non_definition).eq(target.facets.iter().filter(non_definition))
}

fn equal_foreign_keys(desired: &SchemaSnapshot, current: &SchemaSnapshot, source: &SchemaTable, target: &SchemaTable) -> bool {
    let target_keys = target.foreign_keys.iter().map(|foreign_key| (foreign_key.name.as_str(), foreign_key)).collect::<BTreeMap<_, _>>();
    source.foreign_keys.len() == target_keys.len()
        && source.foreign_keys.iter().all(|left| {
            target_keys.get(left.name.as_str()).is_some_and(|right| {
                let source_local = left.target_schema == desired.schema_name;
                let target_local = right.target_schema == current.schema_name;
                source_local == target_local
                    && (source_local || left.target_schema == right.target_schema)
                    && left.target_name == right.target_name
                    && left.columns == right.columns
                    && left.on_update == right.on_update
                    && left.on_delete == right.on_delete
                    && left.match_type == right.match_type
            })
        })
}

fn nullable_type(engine: Engine, column: &SchemaColumn, kind: AppendType) -> Option<Cow<'static, str>> {
    if !column.nullable || column.primary_key != 0 {
        return None;
    }
    let options = serde_json::from_str::<[Option<&str>; 3]>(&column.options).ok()?;
    if engine == Engine::SqlServer {
        // `[extra, computed, collation]`: a character column carries the collation it was declared with; the driver
        // also requires it to be the target database's default, which only the target can tell.
        let collated = matches!(kind, AppendType::SqlserverVarchar | AppendType::SqlserverNvarchar | AppendType::SqlserverChar | AppendType::SqlserverNchar);
        let plain = column.default.is_none() && options[0] == Some("") && options[1] == Some("");
        return if plain && options[2].is_some_and(|collation| collation.is_empty() != collated) { kind.sql_for(engine, &column.data_type) } else { None };
    }
    if options[0] != Some("") || options[2].is_some() {
        return None;
    }
    match engine {
        Engine::Postgres if column.default.is_none() && options[1] == Some("") => kind.sql_for(engine, &column.data_type),
        Engine::Mysql if column.default.as_deref().is_none_or(|value| value == "NULL") && options[1].is_none_or(str::is_empty) => {
            kind.sql_for(engine, &column.data_type)
        }
        _ => None,
    }
}

pub(super) fn quote_identifier(engine: Engine, name: &str) -> Option<String> {
    let sqlserver = engine == Engine::SqlServer;
    if !(engine.supports_full_workspace() || sqlserver)
        || sqlserver && !valid_sql_server_identifier(name)
        || name.is_empty()
        || name.chars().any(|character| {
            character.is_control()
                || matches!(
                    character, '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2069}' | '\u{061C}' | '\u{FEFF}' | '\u{00AD}'
                )
        })
    {
        return None;
    }
    let (open, close) = match engine {
        Engine::Mysql | Engine::ClickHouse => ('`', '`'),
        Engine::SqlServer => ('[', ']'),
        // Unreachable for DuckDB (refused above), which quotes names as PostgreSQL does, and for Redis, which has no
        // SQL names.
        Engine::Postgres | Engine::Cockroach | Engine::DuckDb | Engine::Redis | Engine::MongoDb => ('"', '"'),
    };
    let escaped = name.replace(close, &close.to_string().repeat(2));
    Some(format!("{open}{escaped}{close}"))
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    fn table(schema: &str, name: &str, added: &[&str]) -> Value {
        let mut columns = vec![json!({
            "name":"id","type":"bigint","nullable":false,"default":null,"primary_key":1,"options":"[\"\",\"\",null]"
        })];
        let mut proofs = vec![json!({"name":"id","declaration":"a".repeat(64)})];
        for column in added {
            columns.push(json!({
                "name":column,"type":"integer","nullable":true,"default":null,"primary_key":0,"options":"[\"\",\"\",null]"
            }));
            proofs.push(json!({"name":column,"declaration":"b".repeat(64),"add_type":"pg_integer"}));
        }
        json!({
            "object":{"schema":schema,"name":name,"kind":"table"},
            "columns":columns,"foreign_keys":[],
            "facets":{"object definition":"c".repeat(64)},
            "migration_append":{"structure":"d".repeat(64),"columns":proofs}
        })
    }

    fn snapshot(schema: &str, tables: Vec<Value>, complete: bool) -> SchemaSnapshot {
        serde_json::from_value(json!({
            "engine":"postgres","schema_name":schema,"namespaces":[schema],"scope_complete":complete,"tables":tables
        }))
        .unwrap()
    }

    fn mysql_append_table(schema: &str, name: &str, added: &[&str]) -> Value {
        let mut table = table(schema, name, added);
        for index in 1..=added.len() {
            table["columns"][index]["type"] = json!("int");
            table["migration_append"]["columns"][index]["add_type"] = json!("mysql_integer");
        }
        table
    }

    fn mysql_append_snapshot(schema: &str, tables: Vec<Value>) -> SchemaSnapshot {
        serde_json::from_value(json!({
            "engine":"mysql","schema_name":schema,"namespaces":[schema],"scope_complete":true,"tables":tables
        }))
        .unwrap()
    }

    #[test]
    fn migration_preview_quotes_exact_target_and_keeps_append_order() {
        let desired_name = "source";
        let current_name = "target.\"schema";
        let table_name = "data.\"rows";
        let desired = snapshot(desired_name, vec![table(desired_name, table_name, &["z", "a.\"field"])], true);
        let mut current = snapshot(current_name, vec![table(current_name, table_name, &[])], false);

        let plan = preview(&desired, &current).unwrap();
        assert_eq!(
            plan.sql(),
            concat!(
                "BEGIN;\n\n",
                "ALTER TABLE ONLY \"target.\"\"schema\".\"data.\"\"rows\" ADD COLUMN \"z\" pg_catalog.int4;\n",
                "ALTER TABLE ONLY \"target.\"\"schema\".\"data.\"\"rows\" ADD COLUMN \"a.\"\"field\" pg_catalog.int4;",
                "\n\nCOMMIT;"
            )
        );
        assert_eq!(plan.manual, [Manual { table: String::new(), reason: ManualReason::ScopeIncomplete }]);
        assert!(plan.apply_groups().is_none());
        current.scope_complete = true;
        let [steps]: [Vec<MigrationStep>; 1] = preview(&desired, &current).unwrap().apply_groups().unwrap().try_into().unwrap();
        assert_eq!(steps.iter().map(|step| step.column.as_str()).collect::<Vec<_>>(), ["z", "a.\"field"]);
        assert_eq!(steps[0].source_witness, "017343bdef66777d7c4ec271ff22b84d71160002dc02888b58999a82040cad5a");
        assert_eq!(steps[0].target_witness, "131a64cecf9bd2b970fe821284c97668c2ee16668392bc1e550b8d46feedda56");
        assert!(steps[0].add_default.is_none());
        current.relationships_limited = true;
        assert!(preview(&desired, &current).unwrap().apply_groups().is_none());
        current.relationships_limited = false;
        current.scope_complete = false;
        let reverse = preview(&current, &desired).unwrap();
        assert!(reverse.sql().is_empty());
        assert_eq!(reverse.manual[1].reason, ManualReason::ColumnChanges);
    }

    #[test]
    fn migration_preview_requires_all_columns_and_table_facts_to_be_proven() {
        let current = snapshot("dst", vec![table("dst", "items", &[])], true);
        let good = table("src", "items", &["extra", "last"]);

        let cases = [
            ("/migration_append", Value::Null, ManualReason::AppendProofUnavailable),
            ("/migration_append/structure", json!("e".repeat(64)), ManualReason::OtherChanges),
            ("/migration_append/columns/0/declaration", json!("e".repeat(64)), ManualReason::OtherChanges),
            ("/migration_append/columns/2/add_type", json!("pg_uuid"), ManualReason::UnsupportedColumn),
            ("/columns/2/default", json!("now()"), ManualReason::UnsupportedColumn),
            ("/columns/2/nullable", json!(false), ManualReason::UnsupportedColumn),
            ("/columns/2/options", json!("[\"s\",\"\",null]"), ManualReason::UnsupportedColumn),
            ("/facets", json!({"object definition":"e".repeat(64)}), ManualReason::OtherChanges),
        ];
        for (pointer, replacement, expected) in cases {
            let mut source = good.clone();
            *source.pointer_mut(pointer).unwrap() = replacement;
            let plan = preview(&snapshot("src", vec![source], true), &current).unwrap();
            assert_eq!(plan.manual[0].reason, expected, "{pointer}");
            assert!(plan.statements.is_empty(), "{pointer}");
        }

        let mut partial = good;
        partial["limitations"] = json!(["triggers"]);
        let plan = preview(&snapshot("src", vec![partial], true), &current).unwrap();
        assert_eq!(plan.manual[0].reason, ManualReason::IncompleteMetadata);
        assert!(plan.statements.is_empty());
    }

    #[test]
    fn postgres_migration_reconstructs_constant_and_verified_implicit_constraint() {
        let mut source = table("src", "items", &["next", "Previous"]);
        source["columns"][2]["type"] = json!("bigint");
        source["columns"][2]["nullable"] = json!(false);
        source["columns"][2]["default"] = json!("'-9223372036854775808'::bigint");
        source["migration_append"]["columns"][2]["add_type"] = json!("pg_bigint");
        source["migration_append"]["columns"][2]["add_default"] = json!("-9223372036854775808");
        source["migration_append"]["columns"][2]["add_default_constraint"] = json!("items_Previous_not_null");
        let definition = ring::digest::digest(&ring::digest::SHA256, b"NOT NULL \"Previous\"");
        let hash = definition.as_ref().iter().map(|byte| format!("{byte:02x}")).collect::<Vec<_>>().join("");
        source["facets"]["constraint items_Previous_not_null"] = json!(hash);
        let target = snapshot("dst", vec![table("dst", "items", &[])], true);
        let plan = preview(&snapshot("src", vec![source.clone()], true), &target).unwrap();
        assert!(plan.manual.is_empty());
        assert_eq!(plan.statements.iter().map(|statement| statement.backfill_default).collect::<Vec<_>>(), [None, Some(i64::MIN)]);
        assert_eq!(plan.apply_groups().unwrap()[0][1].add_default.as_deref(), Some("-9223372036854775808"));
        assert_eq!(
            plan.sql(),
            concat!(
                "BEGIN;\n\n",
                "ALTER TABLE ONLY \"dst\".\"items\" ADD COLUMN \"next\" pg_catalog.int4;\n",
                "ALTER TABLE ONLY \"dst\".\"items\" ADD COLUMN \"Previous\" pg_catalog.int8 NOT NULL DEFAULT -9223372036854775808;",
                "\n\nCOMMIT;"
            )
        );

        for (path, replacement) in [
            ("/columns/2/default", json!("(-9223372036854775807 - 1)")),
            ("/columns/2/nullable", json!(true)),
            ("/columns/2/primary_key", json!(2)),
            ("/columns/2/options", json!("[\"\",\"a\",null]")),
            ("/migration_append/columns/2/add_default", json!("-093")),
            ("/migration_append/columns/2/add_default_constraint", json!("custom_constraint")),
            ("/facets/constraint items_Previous_not_null", json!("9".repeat(64))),
        ] {
            let mut invalid = source.clone();
            *invalid.pointer_mut(path).unwrap() = replacement;
            let plan = preview(&snapshot("src", vec![invalid], true), &target).unwrap();
            assert!(plan.sql().is_empty(), "{path}");
            assert_eq!(plan.manual.len(), 1);
        }
    }

    #[test]
    fn mysql_migration_reconstructs_signed_constant_without_replaying_metadata_text() {
        let schema = |name, table| {
            serde_json::from_value(json!({
                "engine":"mysql","schema_name":name,"namespaces":[name],"scope_complete":true,"tables":[table]
            }))
            .unwrap()
        };
        let mut source = table("src", "items", &["score"]);
        source["columns"][1]["type"] = json!("mediumint(9)");
        source["columns"][1]["nullable"] = json!(false);
        source["columns"][1]["default"] = json!("-8388608");
        source["columns"][1]["options"] = json!("[\"\",null,null]");
        source["migration_append"]["columns"][1]["add_type"] = json!("mysql_mediumint");
        source["migration_append"]["columns"][1]["add_default"] = json!("-8388608");
        let target = schema("dst", table("dst", "items", &[]));
        let plan = preview(&schema("src", source.clone()), &target).unwrap();
        assert!(plan.manual.is_empty());
        assert_eq!(plan.sql(), "ALTER TABLE `dst`.`items` ADD COLUMN `score` MEDIUMINT NOT NULL DEFAULT -8388608;");
        assert_eq!(plan.statements[0].backfill_default, Some(-8_388_608));

        source["columns"][1]["type"] = json!("mediumint(9) unsigned");
        let plan = preview(&schema("src", source), &target).unwrap();
        assert!(plan.sql().is_empty());
        assert_eq!(plan.manual[0].reason, ManualReason::UnsupportedColumn);
    }

    #[test]
    fn postgres_migration_preview_reconstructs_numeric_and_timestamp_types_in_one_transaction() {
        let mut source = table("src", "items", &["amount", "recorded_at", "observed_at"]);
        for (index, data_type, proof) in
            [(1, "numeric(28,8)", "pg_numeric"), (2, "timestamp(4) without time zone", "pg_timestamp"), (3, "timestamp(5) with time zone", "pg_timestamptz")]
        {
            source["columns"][index]["type"] = json!(data_type);
            source["migration_append"]["columns"][index]["add_type"] = json!(proof);
        }
        let current = snapshot("dst", vec![table("dst", "items", &[])], true);
        let plan = preview(&snapshot("src", vec![source.clone()], true), &current).unwrap();
        assert!(plan.manual.is_empty());
        assert_eq!(plan.statements.len(), 3);
        assert_eq!(
            plan.sql(),
            concat!(
                "BEGIN;\n\n",
                "ALTER TABLE ONLY \"dst\".\"items\" ADD COLUMN \"amount\" pg_catalog.numeric(28,8);\n",
                "ALTER TABLE ONLY \"dst\".\"items\" ADD COLUMN \"recorded_at\" pg_catalog.timestamp(4);\n",
                "ALTER TABLE ONLY \"dst\".\"items\" ADD COLUMN \"observed_at\" pg_catalog.timestamptz(5);",
                "\n\nCOMMIT;"
            )
        );
        source["columns"][2]["type"] = json!("timestamp(4) with time zone");
        let plan = preview(&snapshot("src", vec![source], true), &current).unwrap();
        assert!(plan.sql().is_empty());
        assert_eq!(plan.manual[0].reason, ManualReason::UnsupportedColumn);
    }

    #[test]
    fn mysql_migration_preview_requires_independent_table_and_column_proofs() {
        fn mysql(schema: &str, table: Value) -> SchemaSnapshot {
            serde_json::from_value(json!({
                "engine":"mysql","schema_name":schema,"namespaces":[schema],"scope_complete":true,"tables":[table]
            }))
            .unwrap()
        }

        let mut source = table("src", "data_table", &["numeric`value"]);
        let target = mysql("dst", table("dst", "data_table", &[]));
        source["columns"][1]["type"] = json!("int(11)");
        source["columns"][1]["default"] = json!("NULL");
        source["columns"][1]["options"] = json!("[\"\",null,null]");
        source["migration_append"]["columns"][1]["add_type"] = json!("mysql_integer");
        source["facets"]["object definition"] = json!("f".repeat(64));
        let plan = preview(&mysql("src", source.clone()), &target).unwrap();
        assert_eq!(plan.sql(), "ALTER TABLE `dst`.`data_table` ADD COLUMN `numeric``value` INT NULL DEFAULT NULL, ALGORITHM=INSTANT;");
        assert!(plan.manual.is_empty());
        let [group]: [Vec<MigrationStep>; 1] = plan.apply_groups().unwrap().try_into().unwrap();
        let [step]: [MigrationStep; 1] = group.try_into().unwrap();
        assert_eq!(step.add_type, AppendType::MysqlInteger);
        assert_eq!(step.data_type, "int");
        assert_eq!(step.add_default, None);
        assert_eq!(
            step.sql(Engine::Mysql, "dst").as_deref(),
            Some("ALTER TABLE `dst`.`data_table` ADD COLUMN `numeric``value` INT NULL DEFAULT NULL, ALGORITHM=INSTANT;")
        );
        let mut partial_target = mysql("dst", table("dst", "data_table", &[]));
        partial_target.scope_complete = false;
        let partial = preview(&mysql("src", source.clone()), &partial_target).unwrap();
        assert!(partial.apply_groups().is_none());
        assert!(!partial.sql().contains("ALGORITHM=INSTANT"));

        source["migration_append"]["structure"] = json!("e".repeat(64));
        let plan = preview(&mysql("src", source), &target).unwrap();
        assert!(plan.sql().is_empty());
        assert_eq!(plan.manual[0].reason, ManualReason::OtherChanges);

        let mut source = table("src", "data_table", &["amount", "recorded_at", "observed_at"]);
        for (index, data_type, proof) in [(1, "decimal(28,8)", "mysql_decimal"), (2, "datetime(4)", "mysql_datetime"), (3, "timestamp(6)", "mysql_timestamp")] {
            source["columns"][index]["type"] = json!(data_type);
            source["columns"][index]["default"] = json!("NULL");
            source["columns"][index]["options"] = json!("[\"\",null,null]");
            source["migration_append"]["columns"][index]["add_type"] = json!(proof);
        }
        let plan = preview(&mysql("src", source), &target).unwrap();
        assert!(plan.manual.is_empty());
        assert!(plan.apply_groups().is_none());
        assert_eq!(
            plan.sql(),
            concat!(
                "ALTER TABLE `dst`.`data_table` ADD COLUMN `amount` DECIMAL(28,8) NULL DEFAULT NULL;\n",
                "ALTER TABLE `dst`.`data_table` ADD COLUMN `recorded_at` DATETIME(4) NULL DEFAULT NULL;\n",
                "ALTER TABLE `dst`.`data_table` ADD COLUMN `observed_at` TIMESTAMP(6) NULL DEFAULT NULL;"
            )
        );
    }

    #[test]
    fn mysql_migration_groups_columns_and_reuses_exact_sql_for_all_tables() {
        let snapshots = |schema, first: &[&str], second: &[&str]| {
            let mut customers = mysql_append_table(schema, "customers", second);
            customers["migration_append"]["structure"] = json!("e".repeat(64));
            mysql_append_snapshot(schema, vec![customers, mysql_append_table(schema, "Inventory", first)])
        };
        let desired = snapshots("src", &["z", "a"], &["tag"]);
        let current = snapshots("dst", &[], &[]);
        let mut plan = preview(&desired, &current).unwrap();
        let [inventory, customers]: [Vec<MigrationStep>; 2] = plan.apply_groups().unwrap().try_into().unwrap();
        assert_eq!(inventory.iter().map(|step| (step.table.as_str(), step.column.as_str())).collect::<Vec<_>>(), [("Inventory", "z"), ("Inventory", "a")]);
        assert_eq!((customers[0].table.as_str(), customers[0].column.as_str()), ("customers", "tag"));
        assert_eq!(inventory[0].source_witness, inventory[1].source_witness);
        assert_eq!(inventory[0].target_witness, inventory[1].target_witness);
        assert_ne!(inventory[0].source_witness, customers[0].source_witness);
        assert_ne!(inventory[0].target_witness, customers[0].target_witness);
        assert_eq!(
            plan.sql(),
            concat!(
                "ALTER TABLE `dst`.`Inventory` ADD COLUMN `z` INT NULL DEFAULT NULL, ADD COLUMN `a` INT NULL DEFAULT NULL, ALGORITHM=INSTANT;\n",
                "ALTER TABLE `dst`.`customers` ADD COLUMN `tag` INT NULL DEFAULT NULL, ALGORITHM=INSTANT;"
            )
        );
        let include = |statement: &Statement| statement.table == "Inventory";
        let groups = plan.apply_groups_for(&include).expect("a selected table remains atomic");
        assert_eq!(groups, [inventory]);
        assert_eq!(
            plan.sql_for(&include),
            "ALTER TABLE `dst`.`Inventory` ADD COLUMN `z` INT NULL DEFAULT NULL, ADD COLUMN `a` INT NULL DEFAULT NULL, ALGORITHM=INSTANT;"
        );
        assert!(plan.apply_groups_for(&|_| false).is_none());
        assert!(plan.sql_for(&|_| false).is_empty());

        plan.statements[1].apply.as_mut().unwrap().target_witness = "f".repeat(64);
        assert!(plan.apply_groups().is_none(), "one table must use the same witness for every column");
        assert!(!plan.sql().contains("ALGORITHM=INSTANT"), "copy-only SQL remains available for the whole script");
    }

    #[test]
    fn mysql_migration_caps_all_groups_and_rejects_case_aliases() {
        let plan_for = |names: &[&str], columns_in_first: usize| {
            let columns = (0..columns_in_first).map(|index| format!("added_{index}")).collect::<Vec<_>>();
            let columns = columns.iter().map(String::as_str).collect::<Vec<_>>();
            let source = names.iter().enumerate().map(|(index, name)| mysql_append_table("src", name, if index == 0 { &columns } else { &["tag"] })).collect();
            let target = names.iter().map(|name| mysql_append_table("dst", name, &[])).collect();
            preview(&mysql_append_snapshot("src", source), &mysql_append_snapshot("dst", target)).unwrap()
        };
        let names = ["a", "b", "c", "d", "e", "f", "g", "h", "i"];
        let accepted = plan_for(&names[..8], 43);
        assert_eq!(accepted.apply_groups().unwrap().iter().map(Vec::len).sum::<usize>(), 50);

        for plan in [plan_for(&names, 1), plan_for(&names[..8], 44), plan_for(&["Stock", "stock"], 1)] {
            assert!(plan.apply_groups().is_none());
            assert!(!plan.sql().is_empty(), "the complete copy-only preview remains available");
            assert!(!plan.sql().contains("ALGORITHM=INSTANT"));
        }
    }

    #[test]
    fn migration_preview_keeps_whole_tables_at_statement_limit() {
        let fields = (0..=MAX_STATEMENTS).map(|index| format!("new{index}")).collect::<Vec<_>>();
        let all = fields.iter().map(String::as_str).collect::<Vec<_>>();
        let current = snapshot("dst", vec![table("dst", "too_many", &[]), table("dst", "usable", &[])], true);
        let desired = snapshot("src", vec![table("src", "too_many", &all), table("src", "usable", &["new_field"])], true);
        let plan = preview(&desired, &current).unwrap();
        assert_eq!(plan.statements.len(), 1);
        assert_eq!(plan.statements[0].table, "usable");
        assert_eq!(plan.manual[0].reason, ManualReason::PreviewLimit);

        let copy_only_count = MigrationStep::MAX_STEPS + 1;
        let desired = snapshot("src", vec![table("src", "usable", &all[..copy_only_count])], true);
        let current = snapshot("dst", vec![table("dst", "usable", &[])], true);
        let copy_only = preview(&desired, &current).unwrap();
        assert_eq!(copy_only.statements.len(), copy_only_count);
        assert!(copy_only.apply_groups().is_none());
    }

    fn index_table(schema: &str, indexes: &[(&str, &[&str])]) -> Value {
        let mut table = table(schema, "items\"view", &["label\"value"]);
        table["facets"]["index complex"] = json!("d".repeat(64));
        let mut proofs = Vec::new();
        for (name, columns) in indexes {
            table["facets"][format!("index {name}")] = json!("e".repeat(64));
            proofs.push(json!({"name":name,"columns":columns}));
        }
        table["migration_indexes"] = json!({"structure":"a".repeat(64),"indexes":proofs});
        table
    }

    fn index_snapshot(schema: &str, table: Value, extra: &[&str]) -> SchemaSnapshot {
        let mut snapshot = snapshot(schema, vec![table], true);
        let mut names = vec!["complex".to_owned(), "items\"view".to_owned()];
        names.extend(extra.iter().map(|name| (*name).to_owned()));
        names.sort();
        snapshot.migration_relation_names = Some(names);
        snapshot
    }

    #[test]
    fn postgres_migration_previews_only_new_proven_indexes_with_exact_quoted_keys() {
        let name = "lookup\"index";
        let source = index_snapshot("src", index_table("src", &[(name, &["label\"value", "id"])]), &[name]);
        let target = index_snapshot("dst\"schema", index_table("dst\"schema", &[]), &[]);
        let plan = preview(&source, &target).unwrap();
        assert!(plan.manual.is_empty());
        assert_eq!(plan.statements[0].index.as_deref(), Some(name));
        assert!(plan.statements[0].column.is_empty());
        assert!(plan.apply_groups().is_none());
        assert_eq!(
            plan.sql(),
            concat!(
                "BEGIN;\nSET LOCAL default_tablespace = '';\n\n",
                "CREATE INDEX \"lookup\"\"index\" ON \"dst\"\"schema\".\"items\"\"view\" USING btree (\"label\"\"value\", \"id\");",
                "\n\nCOMMIT;"
            )
        );
        let reverse = preview(&target, &source).unwrap();
        assert!(reverse.sql().is_empty());
        assert_eq!(reverse.manual[0].reason, ManualReason::OtherChanges);
    }

    #[test]
    fn postgres_migration_rejects_index_collision_unproven_indexes_and_simultaneous_changes() {
        let source = index_table("src", &[("lookup", &["id"])]);
        let source_snapshot = index_snapshot("src", source.clone(), &["lookup"]);
        let target = index_snapshot("dst", index_table("dst", &[]), &[]);
        let occupied = index_snapshot("dst", index_table("dst", &[]), &["lookup"]);
        let plan = preview(&source_snapshot, &occupied).unwrap();
        assert!(plan.sql().is_empty());
        assert_eq!(plan.manual[0].reason, ManualReason::IndexNameCollision);
        let mut no_inventory = index_snapshot("dst", index_table("dst", &[]), &[]);
        no_inventory.migration_relation_names = None;
        assert!(preview(&source_snapshot, &no_inventory).unwrap().sql().is_empty());

        for (pointer, replacement) in [
            ("/facets/object definition", json!("e".repeat(64))),
            ("/facets/index complex", json!("e".repeat(64))),
            ("/migration_indexes/structure", json!("e".repeat(64))),
            ("/migration_indexes/indexes", json!([])),
            ("/migration_append/columns/1/declaration", json!("e".repeat(64))),
        ] {
            let mut changed = source.clone();
            *changed.pointer_mut(pointer).unwrap() = replacement;
            let plan = preview(&index_snapshot("src", changed, &["lookup"]), &target).unwrap();
            assert!(plan.sql().is_empty(), "{pointer}");
            assert_eq!(plan.manual[0].reason, ManualReason::OtherChanges, "{pointer}");
        }

        let mut changed = source;
        let appended = table("src", "items\"view", &["label\"value", "extra"]);
        changed["columns"] = appended["columns"].clone();
        changed["migration_append"] = appended["migration_append"].clone();
        let plan = preview(&index_snapshot("src", changed, &["lookup"]), &target).unwrap();
        assert!(plan.sql().is_empty());
        assert_eq!(plan.manual[0].reason, ManualReason::OtherChanges);

        let name = "é".repeat(32);
        let oversized = index_snapshot("src", index_table("src", &[(&name, &["id"])]), &[&name]);
        let plan = preview(&oversized, &target).unwrap();
        assert!(plan.sql().is_empty());
        assert_eq!(plan.manual[0].reason, ManualReason::OtherChanges);
    }

    fn mysql_index_table(schema: &str, added: &[(&str, &[&str])]) -> Value {
        let mut table = table(schema, "items`data", &["label`value"]);
        table["migration_append"]["columns"][1]["add_type"] = json!("mysql_integer");
        table["columns"][1]["options"] = json!("[\"\",null,null]");
        table["facets"][r#"index ["PRIMARY",1]"#] = json!("a".repeat(64));
        table["facets"][r#"index ["retained",1]"#] = json!("b".repeat(64));
        let mut definitions = json!({"retained":"c".repeat(64)});
        let mut indexes = Vec::new();
        for (name, columns) in added {
            definitions[*name] = json!("d".repeat(64));
            indexes.push(json!({"name":name,"columns":columns}));
            for ordinal in 1..=columns.len() {
                table["facets"][format!("index [{}, {ordinal}]", json!(name))] = json!("e".repeat(64));
            }
        }
        table["migration_indexes"] = json!({"structure":"a".repeat(64),"indexes":indexes,"definitions":definitions});
        table
    }

    fn mysql_index_snapshot(schema: &str, table: Value) -> SchemaSnapshot {
        serde_json::from_value(json!({
            "engine":"mysql","schema_name":schema,"namespaces":[schema],"scope_complete":true,"tables":[table]
        }))
        .unwrap()
    }

    #[test]
    fn mysql_migration_groups_proven_added_indexes_in_one_statement() {
        let mut source = mysql_index_table("src", &[("second", &["id"]), ("first`index", &["label`value", "id"])]);
        source["facets"]["object definition"] = json!("e".repeat(64));
        let facets = source["facets"].as_object_mut().unwrap();
        let retained = facets.remove(r#"index ["retained",1]"#).unwrap();
        facets.insert(r#"index ["retained", 1]"#.into(), retained);
        let source = mysql_index_snapshot("src", source);
        let target = mysql_index_snapshot("dst`schema", mysql_index_table("dst`schema", &[]));
        let plan = preview(&source, &target).unwrap();
        assert!(plan.manual.is_empty());
        assert_eq!(plan.statements.len(), 1);
        assert_eq!(plan.statements[0].index.as_deref(), Some("first`index"));
        assert_eq!(plan.statements[0].additional_indexes, ["second"]);
        assert_eq!(plan.sql(), "ALTER TABLE `dst``schema`.`items``data` ADD INDEX `first``index` (`label``value`, `id`), ADD INDEX `second` (`id`);");
        let reverse = preview(&target, &source).unwrap();
        assert!(reverse.sql().is_empty());
        assert_eq!(reverse.manual[0].reason, ManualReason::OtherChanges);
    }

    #[test]
    fn mysql_migration_rejects_case_collision_or_any_unproven_group_member() {
        let source = mysql_index_table("src", &[("lookup", &["id"]), ("more", &["label`value"])]);
        let target = mysql_index_snapshot("dst", mysql_index_table("dst", &[]));
        let occupied = mysql_index_snapshot("dst", mysql_index_table("dst", &[("LOOKUP", &["id"])]));
        let plan = preview(&mysql_index_snapshot("src", source.clone()), &occupied).unwrap();
        assert!(plan.sql().is_empty());
        assert_eq!(plan.manual[0].reason, ManualReason::IndexNameCollision);

        for (pointer, replacement) in [
            ("/facets/index [\"PRIMARY\",1]", json!("f".repeat(64))),
            ("/facets/index [\"retained\",1]", json!("f".repeat(64))),
            ("/facets/index [\"lookup\", 1]", Value::Null),
            ("/migration_indexes/structure", json!("f".repeat(64))),
            ("/migration_indexes/definitions/retained", json!("f".repeat(64))),
            ("/migration_indexes/indexes", json!([{"name":"lookup","columns":["id"]}])),
            ("/migration_append/columns/1/declaration", json!("f".repeat(64))),
        ] {
            let mut changed = source.clone();
            if replacement.is_null() {
                changed["facets"].as_object_mut().unwrap().remove(pointer.strip_prefix("/facets/").unwrap());
            } else {
                *changed.pointer_mut(pointer).unwrap() = replacement;
            }
            let plan = preview(&mysql_index_snapshot("src", changed), &target).unwrap();
            assert!(plan.sql().is_empty(), "{pointer}");
            assert_eq!(plan.manual[0].reason, ManualReason::OtherChanges, "{pointer}");
        }
    }

    const COLLATION: &str = "SQL_Latin1_General_CP1_CI_AS";

    /// A SQL Server table whose columns after `id` are `(name, type, tag, collation)`.
    fn sqlserver_table(schema: &str, name: &str, added: &[(&str, &str, &str, &str)]) -> Value {
        let mut columns = vec![json!({
            "name":"id","type":"int","nullable":false,"default":null,"primary_key":1,"options":"[\"\",\"\",\"\"]"
        })];
        let mut proofs = vec![json!({"name":"id","declaration":"a".repeat(64)})];
        for (column, data_type, tag, collation) in added {
            columns.push(json!({
                "name":column,"type":data_type,"nullable":true,"default":null,"primary_key":0,
                "options":serde_json::to_string(&["", "", collation]).unwrap()
            }));
            proofs.push(json!({"name":column,"declaration":"b".repeat(64),"add_type":tag}));
        }
        json!({
            "object":{"schema":schema,"name":name,"kind":"table"},
            "columns":columns,"foreign_keys":[],
            "facets":{"index primary key":"e".repeat(64),"object definition":"c".repeat(64)},
            "migration_append":{"structure":"d".repeat(64),"columns":proofs}
        })
    }

    fn sqlserver_snapshot(schema: &str, tables: Vec<Value>) -> SchemaSnapshot {
        serde_json::from_value(json!({
            "engine":"sqlserver","schema_name":schema,"namespaces":[schema],"scope_complete":true,"tables":tables
        }))
        .unwrap()
    }

    #[test]
    fn sqlserver_migration_preview_brackets_names_and_adds_nullable_columns_as_the_driver_does() {
        let added = [
            ("note", "nvarchar(40)", "sqlserver_nvarchar", COLLATION),
            ("amount", "decimal(10,2)", "sqlserver_decimal", ""),
            ("paid]at", "datetime2(3)", "sqlserver_datetime2", ""),
            ("fee", "money", "sqlserver_money", ""),
        ];
        let first = [("tag", "varbinary(max)", "sqlserver_varbinary", "")];
        let desired = sqlserver_snapshot(
            "src",
            vec![sqlserver_table("src", "or]ders", &added), sqlserver_table("src", "Audit", &first), sqlserver_table("src", "same", &[])],
        );
        let current = sqlserver_snapshot(
            "dst]x",
            vec![sqlserver_table("dst]x", "or]ders", &[]), sqlserver_table("dst]x", "Audit", &[]), sqlserver_table("dst]x", "same", &[])],
        );

        let plan = preview(&desired, &current).unwrap();
        assert!(plan.manual.is_empty(), "{:?}", plan.manual);
        let expected = [
            "ALTER TABLE [dst]]x].[Audit] ADD [tag] varbinary(max) NULL;",
            "ALTER TABLE [dst]]x].[or]]ders] ADD [note] nvarchar(40) NULL;",
            "ALTER TABLE [dst]]x].[or]]ders] ADD [amount] decimal(10,2) NULL;",
            "ALTER TABLE [dst]]x].[or]]ders] ADD [paid]]at] datetime2(3) NULL;",
            "ALTER TABLE [dst]]x].[or]]ders] ADD [fee] money NULL;",
        ];
        assert_eq!(plan.sql(), expected.join("\n"), "no transaction wrapper: the driver runs the statements in its own");
        let [steps]: [Vec<MigrationStep>; 1] = plan.apply_groups().unwrap().try_into().unwrap();
        assert_eq!(steps.iter().map(|step| step.sql(Engine::SqlServer, "dst]x").unwrap()).collect::<Vec<_>>(), expected);
        assert_eq!(
            steps.iter().map(|step| (step.table.as_str(), step.data_type.as_str())).collect::<Vec<_>>()[..2],
            [("Audit", "varbinary(max)"), ("or]ders", "nvarchar(40)")]
        );
        assert!(steps.iter().all(|step| step.add_default.is_none()));
        let wire = serde_json::to_value(&steps[1]).unwrap();
        assert_eq!((&wire["add_type"], &wire["data_type"]), (&json!("sqlserver_nvarchar"), &json!("nvarchar(40)")));
        assert!(wire.get("add_default").is_none());
        // Only the selected tables are reviewed, still as one transaction.
        let [audit]: [Vec<MigrationStep>; 1] = plan.apply_groups_for(&|statement| statement.table == "Audit").unwrap().try_into().unwrap();
        assert_eq!(audit.len(), 1);

        // SQL Server names are up to 128 UTF-16 units, not 63 bytes.
        let long = "ş".repeat(128);
        let named = |name: &str| {
            let desired = sqlserver_snapshot("src", vec![sqlserver_table("src", name, &added[1..2])]);
            preview(&desired, &sqlserver_snapshot("dst", vec![sqlserver_table("dst", name, &[])])).unwrap()
        };
        let plan = named(&long);
        assert_eq!(plan.statements[0].sql, format!("ALTER TABLE [dst].[{long}] ADD [amount] decimal(10,2) NULL;"));
        assert!(plan.apply_groups().is_some());
        let plan = named(&format!("{long}x"));
        assert!(plan.statements.is_empty());
        assert_eq!(plan.manual[0].reason, ManualReason::UnsupportedColumn);
    }

    #[test]
    fn sqlserver_migration_preview_requires_plain_nullable_columns_and_equal_facets() {
        let current = sqlserver_snapshot("dst", vec![sqlserver_table("dst", "items", &[])]);
        let good =
            sqlserver_table("src", "items", &[("note", "nvarchar(40)", "sqlserver_nvarchar", COLLATION), ("tag", "varbinary(16)", "sqlserver_varbinary", "")]);
        assert_eq!(preview(&sqlserver_snapshot("src", vec![good.clone()]), &current).unwrap().statements.len(), 2);
        let options = |extra: &str, computed: &str, collation: Option<&str>| json!(serde_json::to_string(&json!([extra, computed, collation])).unwrap());

        let cases = [
            ("/columns/1/options", options("", "", Some("")), ManualReason::UnsupportedColumn),
            ("/columns/1/options", options("", "", None), ManualReason::UnsupportedColumn),
            ("/columns/2/options", options("", "", Some(COLLATION)), ManualReason::UnsupportedColumn),
            ("/columns/1/options", options("IDENTITY(1,1)", "", Some(COLLATION)), ManualReason::UnsupportedColumn),
            ("/columns/1/options", options("SPARSE", "", Some(COLLATION)), ManualReason::UnsupportedColumn),
            ("/columns/2/options", options("", "([id]+(1))", Some("")), ManualReason::UnsupportedColumn),
            ("/columns/2/default", json!("((0))"), ManualReason::UnsupportedColumn),
            ("/columns/2/nullable", json!(false), ManualReason::UnsupportedColumn),
            ("/columns/2/primary_key", json!(2), ManualReason::UnsupportedColumn),
            ("/columns/1/type", json!("nvarchar(040)"), ManualReason::UnsupportedColumn),
            ("/migration_append/columns/2/add_type", json!("pg_bytea"), ManualReason::UnsupportedColumn),
            ("/migration_append/columns/2/add_default", json!("0"), ManualReason::UnsupportedColumn),
            ("/migration_append/columns/2/add_default_constraint", json!("default [tag]"), ManualReason::OtherChanges),
            ("/migration_append/structure", json!("f".repeat(64)), ManualReason::OtherChanges),
            ("/facets/object definition", json!("f".repeat(64)), ManualReason::OtherChanges),
            ("/facets/index primary key", json!("f".repeat(64)), ManualReason::OtherChanges),
        ];
        for (pointer, replacement, expected) in cases {
            let mut source = good.clone();
            // Set the field whether or not the proof already has it.
            let (parent, field) = pointer.rsplit_once('/').unwrap();
            source.pointer_mut(parent).unwrap_or_else(|| panic!("{pointer}"))[field] = replacement;
            let plan = preview(&sqlserver_snapshot("src", vec![source]), &current).unwrap();
            assert_eq!(plan.manual[0].reason, expected, "{pointer}");
            assert!(plan.statements.is_empty(), "{pointer}");
        }
        // A default constraint the source adds with its column is another facet, unlike in PostgreSQL.
        let mut constrained = good;
        constrained["facets"]["constraint default [tag]"] = json!("f".repeat(64));
        let plan = preview(&sqlserver_snapshot("src", vec![constrained]), &current).unwrap();
        assert_eq!(plan.manual[0].reason, ManualReason::OtherChanges);
    }

    #[test]
    fn sqlserver_migration_preview_adds_the_captured_columns_to_a_truncated_target() {
        let desired: SchemaSnapshot = serde_json::from_str(include_str!("testdata/sqlserver_schema_snapshot.json")).unwrap();
        let mut target: Value = serde_json::from_str(include_str!("testdata/sqlserver_schema_snapshot.json")).unwrap();
        target["schema_name"] = json!("mdst");
        for table in target["tables"].as_array_mut().unwrap() {
            table["object"]["schema"] = json!("mdst");
            for key in table["foreign_keys"].as_array_mut().unwrap() {
                if key["target_schema"] == "msrc" {
                    key["target_schema"] = json!("mdst");
                }
            }
            if table["object"]["name"] == "orders" {
                table["columns"].as_array_mut().unwrap().truncate(2);
                table["migration_append"]["columns"].as_array_mut().unwrap().truncate(2);
            }
        }
        let current: SchemaSnapshot = serde_json::from_value(target).unwrap();

        let plan = preview(&desired, &current).unwrap();
        assert!(plan.manual.is_empty(), "{:?}", plan.manual);
        let expected = [
            "ALTER TABLE [mdst].[orders] ADD [note] nvarchar(40) NULL;",
            "ALTER TABLE [mdst].[orders] ADD [amount] decimal(10,2) NULL;",
            "ALTER TABLE [mdst].[orders] ADD [at] datetime2(3) NULL;",
            "ALTER TABLE [mdst].[orders] ADD [tag] varbinary(16) NULL;",
        ];
        assert_eq!(plan.sql(), expected.join("\n"));
        let [steps]: [Vec<MigrationStep>; 1] = plan.apply_groups().unwrap().try_into().unwrap();
        assert_eq!(steps.iter().map(|step| step.sql(Engine::SqlServer, "mdst").unwrap()).collect::<Vec<_>>(), expected);
        assert!(steps.windows(2).all(|pair| pair[0].source_witness == pair[1].source_witness && pair[0].target_witness == pair[1].target_witness));
    }
}
