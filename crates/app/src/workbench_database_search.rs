//! Search relation names and qualified paths while keeping their catalog indices.

use database::Relation;

pub(super) fn matching_relation_indices(relations: &[Relation], query: &str) -> Vec<usize> {
    matching_indices(relations.iter().map(|relation| ("main", relation.name.as_str())), query, false)
}

pub(super) fn matching_server_relation_indices<'a>(relations: impl Iterator<Item = (&'a str, &'a str)>, query: &str) -> Vec<usize> {
    matching_indices(relations, query, true)
}

fn matching_indices<'a>(relations: impl Iterator<Item = (&'a str, &'a str)>, query: &str, search_schemas: bool) -> Vec<usize> {
    let query = query.trim();
    if query.is_empty() {
        return relations.enumerate().map(|(index, _)| index).collect();
    }
    if let Some((schema, name)) = quoted_path(query) {
        return relations
            .enumerate()
            .filter(|(_, (candidate_schema, candidate_name))| schema.matches(candidate_schema) && name.matches(candidate_name))
            .map(|(index, _)| index)
            .collect();
    }
    let query = query.to_lowercase();
    let qualified_sqlite = !search_schemas && query.starts_with("main.");
    let mut ranked: [Vec<usize>; 5] = std::array::from_fn(|_| Vec::new());
    for (index, (schema, name)) in relations.enumerate() {
        let name = name.to_lowercase();
        let rank = if search_schemas {
            let qualified = format!("{}.{name}", schema.to_lowercase());
            if qualified == query {
                0
            } else if name == query {
                1
            } else if name.starts_with(&query) {
                2
            } else if qualified.contains(&query) {
                4
            } else {
                continue;
            }
        } else if name == query {
            1
        } else if name.starts_with(&query) {
            2
        } else if qualified_sqlite && name.starts_with(&query["main.".len()..]) {
            3
        } else if name.contains(&query) {
            4
        } else {
            continue;
        };
        ranked[rank].push(index);
    }
    ranked.into_iter().flatten().collect()
}

enum Identifier {
    Literal(String),
    Folded(String),
}

impl Identifier {
    fn matches(&self, candidate: &str) -> bool {
        match self {
            Self::Literal(value) => candidate == value,
            Self::Folded(value) => candidate.to_lowercase() == *value,
        }
    }
}

/// Interpret only complete qualified paths with an explicitly quoted component.
/// Everything else is still ordinary search text, including partial paths.
fn quoted_path(query: &str) -> Option<(Identifier, Identifier)> {
    let (schema, rest) = identifier(query)?;
    let (name, rest) = identifier(rest.trim_start().strip_prefix('.')?.trim_start())?;
    if !rest.trim().is_empty() || matches!((&schema, &name), (Identifier::Folded(_), Identifier::Folded(_))) {
        return None;
    }
    Some((schema, name))
}

fn identifier(query: &str) -> Option<(Identifier, &str)> {
    let close = match query.as_bytes().first()? {
        b'"' => '"',
        b'`' => '`',
        b'[' => ']',
        _ => {
            let end = query.find('.').unwrap_or(query.len());
            let part = query[..end].trim_end();
            return (!part.is_empty() && !part.contains(['"', '`', '[', ']']) && !part.chars().any(char::is_whitespace))
                .then(|| (Identifier::Folded(part.to_lowercase()), &query[end..]));
        }
    };
    let query = &query[1..];
    let mut value = String::new();
    let mut chars = query.char_indices().peekable();
    while let Some((offset, character)) = chars.next() {
        if character == close && chars.next_if(|&(_, following)| following == close).is_none() {
            return Some((Identifier::Literal(value), &query[offset + 1..]));
        }
        value.push(character);
    }
    None
}

#[cfg(test)]
mod tests {
    use database::RelationKind;

    use super::*;

    fn table(name: &str) -> Relation {
        Relation { name: name.into(), kind: RelationKind::Table }
    }

    #[test]
    fn ranks_exact_prefix_and_substring_matches_in_catalog_order() {
        let catalog = [
            table("archived_café"),
            table("Café summary"),
            table("customer"),
            Relation { name: "CAFÉ".into(), kind: RelationKind::View },
            table("café_totals"),
            table("weekly_café"),
        ];
        assert_eq!(matching_relation_indices(&catalog, " Café "), [3, 1, 4, 0, 5]);
        assert_eq!(matching_relation_indices(&catalog, " 	"), [0, 1, 2, 3, 4, 5]);
        assert!(matching_relation_indices(&catalog, "missing").is_empty());
    }

    #[test]
    fn each_query_maps_to_its_current_catalog_positions() {
        let previous = [table("sales"), table(r#"sales "FY";--"#)];
        let current = [table(r#"sales "FY";--"#), table("unrelated")];
        let query = r#""FY";--"#;
        assert_eq!(matching_relation_indices(&previous, query), [1]);
        assert_eq!(matching_relation_indices(&current, query), [0]);
        assert!(matching_relation_indices(&[], query).is_empty());
    }

    #[test]
    fn sqlite_search_accepts_main_and_quoted_table_names() {
        let catalog = [table("main.sales"), table("sales"), table(r#"sales."Q1""#)];
        assert_eq!(matching_relation_indices(&catalog, "main.sales"), [0, 1, 2]);
        assert_eq!(matching_relation_indices(&catalog, "main.\"sales.\"\"Q1\"\"\""), [2]);
        assert_eq!(matching_relation_indices(&catalog, "main"), [0]);
        assert!(matching_relation_indices(&catalog, "temp.sales").is_empty());
    }

    #[test]
    fn server_search_disambiguates_quoted_paths_and_retains_plain_rank() {
        let catalog = [("team", "sales.ledger"), ("team.sales", "ledger"), ("archive", "ledger"), ("team.sales", "Ledger"), ("staff", "time]logs")];
        let search = |query| matching_server_relation_indices(catalog.into_iter(), query);
        assert_eq!(search("team.sales.ledger"), [0, 1, 3]);
        assert_eq!(search(r#""team.sales"."ledger""#), [1]);
        assert_eq!(search(r#""team"."sales.ledger""#), [0]);
        assert_eq!(search(r#""team.sales"."Ledger""#), [3]);
        assert_eq!(search("`team.sales`.`ledger`"), [1]);
        assert_eq!(search("staff.[time]]logs]"), [4]);
        assert_eq!(search("ledger"), [1, 2, 3, 0]);
        assert_eq!(search("team.sales"), [0, 1, 3]);
    }
}
