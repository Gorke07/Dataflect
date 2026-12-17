//! A bounded relation structure report from the companion.

use std::collections::HashSet;

use database::QueryCancellation;
use serde::Deserialize;

use super::{Endpoint, Engine, ProbeError, RemoteRelation, Request, run, valid_identifier, valid_identifier_for_engine, valid_relation};

const RESPONSE_BYTES: u64 = 1024 * 1024;
const ROWS: usize = 200;
const TEXT_BYTES: usize = 4096;
const VIEW_BYTES: usize = 16 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RelationStructure {
    pub(crate) relation: RemoteRelation,
    pub(crate) columns: Vec<StructureColumn>,
    pub(crate) constraints: Vec<StructureConstraint>,
    pub(crate) indexes: Vec<StructureIndexPart>,
    pub(crate) definition: Option<StructureText>,
    pub(crate) columns_truncated: bool,
    pub(crate) constraints_truncated: bool,
    pub(crate) indexes_truncated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StructureColumn {
    pub(crate) name: String,
    pub(crate) data_type: String,
    pub(crate) nullable: bool,
    pub(crate) default: Option<StructureText>,
    pub(crate) primary_key: usize,
    pub(crate) identity: bool,
    pub(crate) generated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StructureConstraint {
    pub(crate) name: String,
    pub(crate) kind: String,
    pub(crate) definition: StructureText,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StructureIndexPart {
    pub(crate) name: String,
    pub(crate) kind: String,
    pub(crate) method: String,
    pub(crate) position: usize,
    pub(crate) key_part: StructureText,
    pub(crate) details: String,
    pub(crate) predicate: Option<StructureText>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StructureText {
    pub(crate) text: String,
    pub(crate) truncated: bool,
}

pub(crate) fn structure(
    endpoint: Endpoint,
    password: String,
    ca: Option<&str>,
    relation: &RemoteRelation,
    cancellation: &QueryCancellation,
) -> Result<RelationStructure, ProbeError> {
    if !valid_relation(endpoint.engine, relation) {
        return Err(ProbeError::Rejected);
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Reply {
        structure: RelationStructure,
    }

    let reply: Reply = run(Request::new("relation-structure", &endpoint, &password, ca, Some(relation)), cancellation, RESPONSE_BYTES)?;
    let snapshot = reply.structure;
    if snapshot.valid_for(endpoint.engine, relation) { Ok(snapshot) } else { Err(ProbeError::InvalidResponse) }
}

impl RelationStructure {
    pub(in super::super) fn sql_server_columns_complete(&self) -> bool {
        if self.relation.kind != "table"
            || self.columns_truncated
            || self.columns.is_empty()
            || self.columns.iter().any(|column| column.default.as_ref().is_some_and(|value| value.truncated))
        {
            return false;
        }
        let mut primary_key: Vec<_> = self.columns.iter().filter(|column| column.primary_key > 0).collect();
        primary_key.sort_unstable_by_key(|column| column.primary_key);
        primary_key.iter().enumerate().all(|(index, column)| column.primary_key == index + 1 && !column.nullable)
    }

    pub(crate) fn is_complete(&self) -> bool {
        !self.columns_truncated
            && !self.constraints_truncated
            && !self.indexes_truncated
            && self.columns.iter().all(|column| column.default.as_ref().is_none_or(|value| !value.truncated))
            && self.constraints.iter().all(|constraint| !constraint.definition.truncated)
            && self.indexes.iter().all(|part| !part.key_part.truncated && part.predicate.as_ref().is_none_or(|value| !value.truncated))
            && self.definition.as_ref().map_or_else(|| !matches!(self.relation.kind.as_str(), "view" | "materialized view"), |value| !value.truncated)
    }

    fn valid_for(&self, engine: Engine, relation: &RemoteRelation) -> bool {
        let kind = relation.kind.as_str();
        let view = matches!(kind, "view" | "materialized view");
        if !valid_relation(engine, relation)
            || &self.relation != relation
            || self.columns.len() > ROWS
            || self.constraints.len() > ROWS
            || self.indexes.len() > ROWS
            || (engine == Engine::SqlServer && self.columns.is_empty())
        {
            return false;
        }
        if (!matches!(kind, "table" | "foreign table") && (!self.constraints.is_empty() || self.constraints_truncated))
            || (!matches!(kind, "table" | "materialized view") && (!self.indexes.is_empty() || self.indexes_truncated))
            || (self.definition.is_some() && !view)
            || (engine == Engine::Postgres && view && self.definition.is_none())
            || self.definition.as_ref().is_some_and(|value| !value.fits(VIEW_BYTES) || value.text.is_empty())
        {
            return false;
        }
        let mut names = HashSet::new();
        let mut pk = HashSet::new();
        self.columns.iter().all(|column| {
            valid_identifier_for_engine(engine, &column.name)
                && names.insert(&column.name)
                && (if engine != Engine::Postgres {
                    !column.data_type.is_empty() && column.data_type.len() <= TEXT_BYTES && !column.data_type.contains('\0')
                } else {
                    valid_identifier(&column.data_type)
                })
                && (column.primary_key == 0 || pk.insert(column.primary_key))
                && column.default.as_ref().is_none_or(|value| value.fits(TEXT_BYTES))
        }) && self.constraints.iter().all(|constraint| {
            valid_identifier_for_engine(engine, &constraint.name)
                && matches!(constraint.kind.as_str(), "Primary key" | "Unique" | "Foreign key" | "Check" | "Exclusion" | "Not null")
                && (engine != Engine::SqlServer || !matches!(constraint.kind.as_str(), "Exclusion" | "Not null"))
                && constraint.definition.fits(TEXT_BYTES)
        }) && self.valid_indexes(engine)
    }

    fn valid_indexes(&self, engine: Engine) -> bool {
        let mut previous: Option<&StructureIndexPart> = None;
        let mut names = HashSet::new();
        for part in &self.indexes {
            if !valid_identifier_for_engine(engine, &part.name)
                || !valid_identifier(&part.method)
                || !matches!(part.kind.as_str(), "Primary" | "Exclusion" | "Unique" | "Index")
                || (engine == Engine::SqlServer && part.kind == "Exclusion")
                || !part.key_part.fits(TEXT_BYTES)
                || part.predicate.as_ref().is_some_and(|value| !value.fits(TEXT_BYTES) || value.text.is_empty())
                || part.details.split(", ").any(|detail| detail == "Partial") != part.predicate.is_some()
                || part.details.len() > TEXT_BYTES
                || part.details.contains('\0')
            {
                return false;
            }
            if let Some(prev) = previous.filter(|prev| prev.name == part.name) {
                if prev.position.checked_add(1) != Some(part.position)
                    || prev.kind != part.kind
                    || prev.method != part.method
                    || prev.predicate != part.predicate
                {
                    return false;
                }
            } else if part.position != 1 || !names.insert(&part.name) {
                return false;
            }
            previous = Some(part);
        }
        true
    }
}

impl StructureText {
    fn fits(&self, bytes: usize) -> bool {
        self.text.len() <= bytes && !self.text.contains('\0')
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_exact_identity_and_distinguishes_clipped_metadata() {
        let relation = RemoteRelation { schema: "Test".into(), name: "Items".into(), kind: "table".into() };
        let structure = serde_json::json!({
            "relation": relation,
            "columns":[{"name":"id","data_type":"bigint","nullable":false,"primary_key":1,"identity":true,"generated":false}],
            "constraints":[], "indexes":[],"columns_truncated":false,"constraints_truncated":false,"indexes_truncated":false
        });
        let mut structure: RelationStructure = serde_json::from_value(structure).unwrap();
        assert!(structure.valid_for(Engine::Postgres, &relation));
        assert!(structure.is_complete());
        assert!(!structure.valid_for(Engine::Postgres, &RemoteRelation { name: "items".into(), ..relation.clone() }));
        structure.columns[0].default = Some(StructureText { text: "nextval(".into(), truncated: true });
        assert!(structure.valid_for(Engine::Postgres, &relation));
        assert!(!structure.is_complete());
        structure.columns.push(structure.columns[0].clone());
        assert!(!structure.valid_for(Engine::Postgres, &relation));
    }

    #[test]
    fn rejects_noncontiguous_index_parts() {
        let relation = RemoteRelation { schema: "Test".into(), name: "Items".into(), kind: "materialized view".into() };
        let structure = serde_json::json!({
            "relation": relation, "columns":[],"constraints":[],
            "indexes":[{"name":"test_index","kind":"Index","method":"btree","position":2,"key_part":{"text":"name","truncated":false},"details":"Ascending"}],
            "definition":{"text":"SELECT 'item' AS name;","truncated":false},"columns_truncated":false,"constraints_truncated":false,"indexes_truncated":false
        });
        assert!(!serde_json::from_value::<RelationStructure>(structure).unwrap().valid_for(Engine::Postgres, &relation));
    }

    #[test]
    fn mysql_can_report_view_columns_without_definition_permission() {
        let relation = RemoteRelation { schema: "Test".into(), name: "Items".into(), kind: "view".into() };
        let structure = serde_json::json!({
            "relation": relation,
            "columns":[{"name":"id","data_type":"bigint","nullable":false,"primary_key":0,"identity":false,"generated":false}],
            "constraints":[], "indexes":[],"columns_truncated":false,"constraints_truncated":false,"indexes_truncated":false
        });
        let structure: RelationStructure = serde_json::from_value(structure).unwrap();
        assert!(structure.valid_for(Engine::Mysql, &relation));
        assert!(!structure.valid_for(Engine::Postgres, &relation));
        assert!(!structure.is_complete());
    }

    #[test]
    fn sql_server_structure_accepts_visible_metadata_and_rejects_different_object() {
        let relation = RemoteRelation { schema: "Sales".into(), name: "Order]Items".into(), kind: "table".into() };
        let structure = serde_json::json!({
            "relation": relation,
            "columns":[
                {"name":"tenant","data_type":"int","nullable":false,"primary_key":1,"identity":false,"generated":false},
                {"name":"id","data_type":"bigint","nullable":false,"primary_key":2,"identity":true,"generated":false},
                {"name":"label","data_type":"nvarchar(80)","nullable":true,"primary_key":0,"identity":false,"generated":false}
            ],
            "constraints":[{"name":"PK_items","kind":"Primary key","definition":{"text":"PRIMARY KEY ([tenant], [id])","truncated":false}}],
            "indexes":[
                {"name":"PK_items","kind":"Primary","method":"CLUSTERED","position":1,"key_part":{"text":"[tenant]","truncated":false},"details":"Ascending"},
                {"name":"PK_items","kind":"Primary","method":"CLUSTERED","position":2,"key_part":{"text":"[id]","truncated":false},"details":"Ascending"}
            ],
            "columns_truncated":false,"constraints_truncated":true,"indexes_truncated":false
        });
        let mut structure: RelationStructure = serde_json::from_value(structure).unwrap();
        assert!(structure.valid_for(Engine::SqlServer, &relation));
        assert!(!structure.is_complete());
        assert!(structure.sql_server_columns_complete(), "incomplete non-column metadata does not affect a column comparison");
        structure.columns_truncated = true;
        assert!(!structure.sql_server_columns_complete());
        structure.columns_truncated = false;
        structure.columns[1].primary_key = 3;
        assert!(!structure.sql_server_columns_complete());
        structure.columns[1].primary_key = 2;
        structure.columns[1].nullable = true;
        assert!(!structure.sql_server_columns_complete());
        structure.columns[1].nullable = false;
        structure.columns[2].default = Some(StructureText { text: "clipped".into(), truncated: true });
        assert!(!structure.sql_server_columns_complete());
        structure.columns[2].default = None;
        assert!(structure.sql_server_columns_complete());
        assert!(!structure.valid_for(Engine::SqlServer, &RemoteRelation { schema: "sales".into(), ..relation.clone() }));
        structure.indexes[1].position = 3;
        assert!(!structure.valid_for(Engine::SqlServer, &relation));
    }

    #[test]
    fn sql_server_view_definition_can_be_unavailable() {
        let relation = RemoteRelation { schema: "Sales".into(), name: "OpenOrders".into(), kind: "view".into() };
        let mut structure = RelationStructure {
            relation: relation.clone(),
            columns: vec![StructureColumn {
                name: "id".into(),
                data_type: "int".into(),
                nullable: false,
                default: None,
                primary_key: 0,
                identity: false,
                generated: false,
            }],
            constraints: Vec::new(),
            indexes: Vec::new(),
            definition: None,
            columns_truncated: false,
            constraints_truncated: false,
            indexes_truncated: false,
        };
        assert!(structure.valid_for(Engine::SqlServer, &relation));
        assert!(!structure.is_complete());
        structure.definition = Some(StructureText { text: "CREATE VIEW Sales.OpenOrders AS SELECT id FROM Sales.Orders".into(), truncated: false });
        assert!(structure.valid_for(Engine::SqlServer, &relation));
        assert!(structure.is_complete());
    }
}
