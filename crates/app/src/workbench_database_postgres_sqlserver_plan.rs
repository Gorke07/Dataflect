//! Validates the SQL Server companion's estimated operator tree.

use std::collections::HashSet;

use database::{Cell, Preview};

const COLUMNS: [&str; 6] = ["Node", "Parent", "Physical operator", "Logical operator", "Estimated rows", "Estimated subtree cost"];
const MAX_NODES: usize = 200;
const MAX_DEPTH: usize = 128;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Plan {
    pub(super) nodes: Vec<Node>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Node {
    pub(super) id: u32,
    pub(super) depth: usize,
    pub(super) physical: String,
    pub(super) logical: String,
    pub(super) estimated_rows: String,
    pub(super) estimated_cost: String,
}

impl Plan {
    pub(super) fn into_outline(self) -> super::super::query_plan::Plan {
        use super::super::query_plan::Step;

        let mut ancestors = Vec::new();
        let steps = self
            .nodes
            .into_iter()
            .map(|node| {
                ancestors.truncate(node.depth);
                let parent = ancestors.last().copied();
                ancestors.push(node.id);
                let operation = if node.physical == node.logical { node.physical } else { format!("{} · {}", node.physical, node.logical) };
                Step { id: node.id, parent, operation, estimated_rows: Some(node.estimated_rows), estimated_cost: Some(node.estimated_cost) }
            })
            .collect();
        super::super::query_plan::Plan { steps }
    }

    pub(super) fn parse(preview: &Preview) -> Option<Self> {
        if preview.columns != COLUMNS || preview.more_rows || preview.hidden_columns != 0 || !(1..=MAX_NODES).contains(&preview.rows.len()) {
            return None;
        }
        let mut nodes = Vec::with_capacity(preview.rows.len());
        let mut seen = HashSet::with_capacity(preview.rows.len());
        let mut ancestors = Vec::new();
        for (index, row) in preview.rows.iter().enumerate() {
            let [id, parent, physical, logical, estimated_rows, estimated_cost] = row.as_slice() else { return None };
            let id = node_id(id)?;
            if !seen.insert(id) {
                return None;
            }
            if index == 0 {
                if !matches!(parent, Cell::Null) {
                    return None;
                }
            } else {
                let parent = node_id(parent)?;
                // The companion writes preorder, so a child cannot reopen a
                // branch that already ended. Each subtree is contiguous.
                let ancestor = ancestors.iter().rposition(|&ancestor| ancestor == parent)?;
                ancestors.truncate(ancestor + 1);
            }
            let depth = ancestors.len();
            if depth >= MAX_DEPTH {
                return None;
            }
            ancestors.push(id);
            nodes.push(Node {
                id,
                depth,
                physical: operator(physical)?.to_owned(),
                logical: operator(logical)?.to_owned(),
                estimated_rows: estimate(estimated_rows)?.to_owned(),
                estimated_cost: estimate(estimated_cost)?.to_owned(),
            });
        }
        Some(Self { nodes })
    }
}

fn complete_text(cell: &Cell) -> Option<&str> {
    match cell {
        Cell::Text { value, complete: true } => Some(value),
        _ => None,
    }
}

fn node_id(cell: &Cell) -> Option<u32> {
    let text = complete_text(cell)?;
    if text.len() > 10 || !decimal_digits(text) || text.len() > 1 && text.starts_with('0') {
        return None;
    }
    text.parse().ok().filter(|&id| id <= i32::MAX as u32)
}

fn operator(cell: &Cell) -> Option<&str> {
    let text = complete_text(cell)?;
    (text.len() <= 80
        && text.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
        && text.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b' ' | b'(' | b')' | b'/' | b'-')))
    .then_some(text)
}

fn estimate(cell: &Cell) -> Option<&str> {
    let text = complete_text(cell)?;
    if text.len() > 40 {
        return None;
    }
    let significand = match text.split_once(['e', 'E']) {
        Some((significand, exponent)) => {
            if !decimal_digits(exponent.strip_prefix(['+', '-']).unwrap_or(exponent)) {
                return None;
            }
            significand
        }
        None => text,
    };
    let valid_shape = match significand.split_once('.') {
        Some((whole, fraction)) => decimal_digits(whole) && decimal_digits(fraction),
        None => decimal_digits(significand),
    };
    (valid_shape && text.parse::<f64>().is_ok_and(|number| number.is_finite())).then_some(text)
}

fn decimal_digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(value: impl Into<String>) -> Cell {
        Cell::Text { value: value.into(), complete: true }
    }

    fn row(id: u32, parent: Option<u32>) -> Vec<Cell> {
        vec![
            text(id.to_string()),
            parent.map_or(Cell::Null, |id| text(id.to_string())),
            text("Index Seek"),
            text("Index Seek"),
            text("1.25E+02"),
            text("0.0032"),
        ]
    }

    fn preview(rows: Vec<Vec<Cell>>) -> Preview {
        Preview { columns: COLUMNS.map(str::to_owned).into(), rows, more_rows: false, hidden_columns: 0 }
    }

    #[test]
    fn sql_server_plan_preserves_estimates_and_scoped_preorder() {
        let raw = preview(vec![row(42, None), row(9, Some(42)), row(0, Some(9)), row(12, Some(42)), row(i32::MAX as u32, Some(12))]);
        let plan = Plan::parse(&raw).expect("one complete tree");
        assert_eq!(plan.nodes.iter().map(|node| (node.id, node.depth)).collect::<Vec<_>>(), [(42, 0), (9, 1), (0, 2), (12, 1), (i32::MAX as u32, 2)]);
        assert_eq!(plan.nodes[0].physical, "Index Seek");
        assert_eq!(plan.nodes[0].logical, "Index Seek");
        assert_eq!(plan.nodes[0].estimated_rows, "1.25E+02");
        assert_eq!(plan.nodes[0].estimated_cost, "0.0032");
    }

    #[test]
    fn sql_server_plan_refuses_missing_duplicate_or_closed_parents() {
        for rows in [
            vec![row(1, Some(1))],
            vec![row(1, None), row(2, None)],
            vec![row(1, None), row(1, Some(1))],
            vec![row(1, None), row(2, Some(2))],
            vec![row(1, None), row(2, Some(99))],
            vec![row(1, None), row(2, Some(3)), row(3, Some(1))],
            vec![row(1, None), row(2, Some(1)), row(3, Some(1)), row(4, Some(2))],
        ] {
            assert!(Plan::parse(&preview(rows)).is_none());
        }
    }

    #[test]
    fn sql_server_plan_rejects_incomplete_grid_or_unsafe_fields() {
        let mut original = preview(vec![row(1, None)]);
        for (column, value) in [
            (0, text("01")),
            (0, text("+1")),
            (0, text("2147483648")),
            (0, Cell::Integer(1)),
            (1, text("")),
            (2, text("<script>")),
            (2, text("Index\nSeek")),
            (2, text("x".repeat(81))),
            (3, Cell::Text { value: "Sort".to_owned(), complete: false }),
            (4, text("-0")),
            (4, text("1e999")),
            (4, text("0x1")),
            (4, text("+1")),
            (4, text("1e+")),
            (4, text("1.0.0")),
            (5, text("NaN")),
            (5, text("Infinity")),
            (5, text("0".repeat(41))),
            (5, Cell::Blob { prefix: vec![0], length: 1 }),
        ] {
            let mut changed = original.clone();
            changed.rows[0][column] = value;
            assert!(Plan::parse(&changed).is_none(), "{:?}", changed.rows[0][column]);
        }
        original.more_rows = true;
        assert!(Plan::parse(&original).is_none());
        original.more_rows = false;
        original.hidden_columns = 1;
        assert!(Plan::parse(&original).is_none());
        original.hidden_columns = 0;
        original.columns.swap(0, 1);
        assert!(Plan::parse(&original).is_none());
        let mut narrow = row(1, None);
        narrow.pop();
        assert!(Plan::parse(&preview(vec![narrow])).is_none());
        assert!(Plan::parse(&preview(vec![])).is_none());
    }

    #[test]
    fn sql_server_plan_enforces_node_and_depth_bounds() {
        let wide = |count| preview((0..count).map(|id| row(id, (id > 0).then_some(0))).collect());
        assert!(Plan::parse(&wide(MAX_NODES as u32)).is_some());
        assert!(Plan::parse(&wide(MAX_NODES as u32 + 1)).is_none());
        let deep = |count| preview((0..count).map(|id: u32| row(id, id.checked_sub(1))).collect());
        assert!(Plan::parse(&deep(MAX_DEPTH as u32)).is_some());
        assert!(Plan::parse(&deep(MAX_DEPTH as u32 + 1)).is_none());
    }
}
