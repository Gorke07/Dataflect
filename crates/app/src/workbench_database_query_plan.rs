//! Interpret estimated query plans for the SQL results pane.

use database::{Cell, Preview};
use std::collections::{HashMap, HashSet};

const MAX_STEPS: usize = 200;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Step {
    pub(super) id: u32,
    pub(super) parent: Option<u32>,
    pub(super) operation: String,
    pub(super) estimated_rows: Option<String>,
    pub(super) estimated_cost: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Plan {
    pub(super) steps: Vec<Step>,
}

impl Plan {
    pub(super) fn sqlite(preview: &Preview) -> Option<Self> {
        if !complete(preview) || preview.columns != ["id", "parent", "notused", "detail"] {
            return None;
        }
        let mut steps = Vec::with_capacity(preview.rows.len());
        let mut children = HashMap::<Option<u32>, Vec<usize>>::new();
        let mut ids = HashSet::new();
        for row in &preview.rows {
            let [Cell::Integer(id), Cell::Integer(parent), Cell::Integer(_), detail] = row.as_slice() else { return None };
            let id = u32::try_from(*id).ok().filter(|&id| id != 0)?;
            if !ids.insert(id) {
                return None;
            }
            let parent = if *parent == 0 { None } else { Some(u32::try_from(*parent).ok()?) };
            children.entry(parent).or_default().push(steps.len());
            steps.push(Step { id, parent, operation: complete_text(detail)?.to_owned(), estimated_rows: None, estimated_cost: None });
        }
        let mut stack = children.remove(&None)?;
        stack.reverse();
        let mut ordered = Vec::with_capacity(steps.len());
        let mut steps = steps.into_iter().map(Some).collect::<Vec<_>>();
        while let Some(index) = stack.pop() {
            let step = steps[index].take()?;
            if let Some(children) = children.remove(&Some(step.id)) {
                stack.extend(children.into_iter().rev());
            }
            ordered.push(step);
        }
        children.is_empty().then_some(Self { steps: ordered })
    }

    pub(super) fn postgres(preview: &Preview) -> Option<Self> {
        if !complete(preview) || preview.columns != ["QUERY PLAN"] {
            return None;
        }
        let mut steps = Vec::new();
        let mut ancestors = Vec::new();
        for row in &preview.rows {
            let [line] = row.as_slice() else { return None };
            let line = complete_text(line)?;
            let start = line.trim_start_matches(' ');
            let indent = line.len() - start.len();
            let operation = if let Some(child) = start.strip_prefix("->  ") {
                child
            } else if indent == 0 {
                start
            } else {
                continue;
            };
            let Some((operation, estimates)) = operation.rsplit_once("  (cost=") else { continue };
            let (cost, estimates) = estimates.split_once(" rows=")?;
            let (_, total) = cost.split_once("..")?;
            let (rows, width) = estimates.split_once(" width=")?;
            if operation.is_empty() || width.strip_suffix(')')?.parse::<u64>().is_err() || rows.parse::<u64>().is_err() || !finite_estimate(total) {
                return None;
            }
            while ancestors.last().is_some_and(|&(ancestor, _)| ancestor >= indent) {
                ancestors.pop();
            }
            let id = u32::try_from(steps.len()).ok()?;
            let parent = ancestors.last().map(|&(_, id)| id);
            if indent > 0 && parent.is_none() {
                return None;
            }
            steps.push(Step { id, parent, operation: operation.to_owned(), estimated_rows: Some(rows.to_owned()), estimated_cost: Some(total.to_owned()) });
            ancestors.push((indent, id));
        }
        (!steps.is_empty()).then_some(Self { steps })
    }

    pub(super) fn mysql(preview: &Preview) -> Option<Self> {
        if !complete(preview) {
            return None;
        }
        let column = |name: &str| preview.columns.iter().position(|column| column.eq_ignore_ascii_case(name));
        let (id, select_type, table, access, rows, extra) =
            (column("id")?, column("select_type")?, column("table")?, column("type")?, column("rows")?, column("Extra")?);
        let mut steps = Vec::new();
        let mut group = None;
        for row in &preview.rows {
            let select_type = complete_text(row.get(select_type)?)?;
            let statement_id = optional_count(row.get(id)?)?;
            let parent = if let Some(statement_id) = statement_id {
                if group.as_ref().is_none_or(|(active, kind, _)| *active != statement_id || *kind != select_type) {
                    let id = u32::try_from(steps.len()).ok()?;
                    steps.push(Step { id, parent: None, operation: format!("{select_type} #{statement_id}"), estimated_rows: None, estimated_cost: None });
                    group = Some((statement_id, select_type, id));
                }
                group.as_ref().map(|(_, _, id)| *id)
            } else {
                group = None;
                None
            };
            let operation = match (row.get(table)?, row.get(access)?) {
                (Cell::Null, Cell::Null) => optional_text(row.get(extra)?)?.unwrap_or(select_type).to_owned(),
                (table, access) => {
                    let table = complete_text(table)?;
                    optional_text(access)?.map_or_else(|| table.to_owned(), |access| format!("{table} · {access}"))
                }
            };
            steps.push(Step {
                id: u32::try_from(steps.len()).ok()?,
                parent,
                operation,
                estimated_rows: optional_count(row.get(rows)?)?.map(|rows| rows.to_string()),
                estimated_cost: None,
            });
        }
        Some(Self { steps })
    }
}

fn complete(preview: &Preview) -> bool {
    !preview.more_rows && preview.hidden_columns == 0 && (1..=MAX_STEPS).contains(&preview.rows.len())
}

fn complete_text(cell: &Cell) -> Option<&str> {
    match cell {
        Cell::Text { value, complete: true } => Some(value),
        _ => None,
    }
}

fn optional_text(cell: &Cell) -> Option<Option<&str>> {
    match cell {
        Cell::Null => Some(None),
        _ => complete_text(cell).map(Some),
    }
}

fn optional_count(cell: &Cell) -> Option<Option<u64>> {
    match cell {
        Cell::Null => Some(None),
        Cell::Integer(value) => u64::try_from(*value).ok().map(Some),
        _ => complete_text(cell)?.parse().ok().map(Some),
    }
}

fn finite_estimate(value: &str) -> bool {
    value.parse::<f64>().is_ok_and(|value| value.is_finite() && value >= 0.)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(value: &str) -> Cell {
        Cell::Text { value: value.to_owned(), complete: true }
    }

    #[test]
    fn postgres_plan_preserves_parentage_and_ignores_predicate_details() {
        let lines = [
            "Hash Join  (cost=1.02..5.05 rows=7 width=12)",
            "  Hash Cond: (first.id = second.id)",
            "  ->  Seq Scan on first  (cost=0.00..1.02 rows=2 width=8)",
            "  ->  Hash  (cost=1.01..1.01 rows=1 width=4)",
            "        ->  Seq Scan on second  (cost=0.00..1.01 rows=1 width=4)",
            "              Filter: (name = 'a  (cost=literal'::text)",
        ];
        let preview =
            Preview { columns: vec!["QUERY PLAN".into()], rows: lines.iter().map(|line| vec![text(line)]).collect(), more_rows: false, hidden_columns: 0 };
        let plan = Plan::postgres(&preview).expect("complete PostgreSQL plan");
        assert_eq!(plan.steps.iter().map(|step| step.parent).collect::<Vec<_>>(), [None, Some(0), Some(0), Some(2)]);
        assert_eq!(plan.steps[0].estimated_rows.as_deref(), Some("7"));
        assert_eq!(plan.steps[0].estimated_cost.as_deref(), Some("5.05"));
    }

    #[test]
    fn sqlite_plan_orders_forest_and_requires_resolved_parents() {
        let row = |id, parent| vec![Cell::Integer(id), Cell::Integer(parent), Cell::Integer(0), text("SCAN items")];
        let mut preview = Preview {
            columns: ["id", "parent", "notused", "detail"].map(str::to_owned).into(),
            rows: vec![row(3, 0), row(6, 0), row(9, 3)],
            more_rows: false,
            hidden_columns: 0,
        };
        let plan = Plan::sqlite(&preview).expect("complete SQLite forest");
        assert_eq!(plan.steps.iter().map(|step| (step.id, step.parent)).collect::<Vec<_>>(), [(3, None), (9, Some(3)), (6, None)]);
        assert_eq!(plan.steps[0].estimated_rows, None);
        preview.rows[2][1] = Cell::Integer(9);
        assert!(Plan::sqlite(&preview).is_none());
    }

    #[test]
    fn mysql_plan_groups_adjacent_accesses_by_select_block() {
        let preview = Preview {
            columns: ["id", "select_type", "table", "type", "rows", "Extra"].map(str::to_owned).into(),
            rows: vec![
                vec![Cell::Integer(1), text("PRIMARY"), text("customers"), text("ALL"), text("100"), Cell::Null],
                vec![Cell::Integer(1), text("PRIMARY"), text("orders"), text("ref"), Cell::Integer(4), Cell::Null],
                vec![Cell::Integer(2), text("SUBQUERY"), Cell::Null, Cell::Null, Cell::Null, text("No tables used")],
            ],
            more_rows: false,
            hidden_columns: 0,
        };
        let plan = Plan::mysql(&preview).expect("valid MariaDB and MySQL plan");
        assert_eq!(plan.steps.iter().map(|step| step.parent).collect::<Vec<_>>(), [None, Some(0), Some(0), None, Some(3)]);
        assert_eq!(plan.steps[2].operation, "orders · ref");
        assert_eq!(plan.steps[2].estimated_rows.as_deref(), Some("4"));
        assert_eq!(plan.steps[2].estimated_cost, None);
    }
}
