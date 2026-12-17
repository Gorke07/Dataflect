//! Verify the canonical MySQL plan against exact staged identifiers and values.

use super::{Draft, PlannedArg, PlannedGuard, PlannedUpdate, ProbeError, RemoteRelation, ReviewedStatement, UpdateDraft, WireCell};
use std::collections::{BTreeMap, HashSet};

pub(super) fn verify(update: PlannedUpdate, relation: &RemoteRelation, draft: &UpdateDraft) -> Result<ReviewedStatement, ProbeError> {
    let PlannedUpdate { sql, args, guard, insert_columns } = update;
    let table = format!("{}.{}", quote(&relation.schema), quote(&relation.name));
    let guard_sql = match (&draft.0, guard, insert_columns) {
        (Draft::Update { column, original, replacement }, Some(guard), None) => {
            let old = original.get(column).ok_or(ProbeError::InvalidResponse)?;
            let predicate = guard_predicate(&guard, &table, original, Some(column)).ok_or(ProbeError::InvalidResponse)?;
            let column = quote(column);
            let [new_arg, keys @ .., old_arg] = args.as_slice() else { return Err(ProbeError::InvalidResponse) };
            if !matches_text(new_arg.as_ref(), replacement)
                || keys != guard.args
                || !matches_text(old_arg.as_ref(), old)
                || sql != format!("UPDATE {table} SET {column} = ? WHERE {predicate} AND {column} <=> ?")
            {
                return Err(ProbeError::InvalidResponse);
            }
            guard.sql
        }
        (Draft::Insert { values }, None, columns) => {
            let expected_sql = match columns {
                None if values.is_empty() && args.is_empty() => format!("INSERT INTO {table} () VALUES ()"),
                Some(columns) if !columns.is_empty() && columns.len() == values.len() && columns.len() == args.len() => {
                    let mut seen = HashSet::new();
                    if columns
                        .iter()
                        .zip(&args)
                        .any(|(column, arg)| !seen.insert(column) || values.get(column).is_none_or(|cell| !matches_text(arg.as_ref(), cell)))
                    {
                        return Err(ProbeError::InvalidResponse);
                    }
                    let names = columns.iter().map(|column| quote(column)).collect::<Vec<_>>().join(", ");
                    let binds = vec!["?"; columns.len()].join(", ");
                    format!("INSERT INTO {table} ({names}) VALUES ({binds})")
                }
                _ => return Err(ProbeError::InvalidResponse),
            };
            if sql != expected_sql {
                return Err(ProbeError::InvalidResponse);
            }
            String::new()
        }
        (Draft::Delete { original }, Some(guard), None) => {
            let predicate = guard_predicate(&guard, &table, original, None).ok_or(ProbeError::InvalidResponse)?;
            if args != guard.args || sql != format!("DELETE FROM {table} WHERE {predicate}") {
                return Err(ProbeError::InvalidResponse);
            }
            guard.sql
        }
        _ => return Err(ProbeError::InvalidResponse),
    };
    Ok(ReviewedStatement { sql, guard_sql })
}

fn guard_predicate<'a>(guard: &'a PlannedGuard, table: &str, original: &BTreeMap<String, WireCell>, update_column: Option<&str>) -> Option<&'a str> {
    let keys = guard.key_columns.as_ref()?;
    if keys.is_empty() || keys.len() != guard.args.len() || keys.len() > original.len() || guard.float32_keys.as_ref().is_some_and(Vec::is_empty) {
        return None;
    }
    let mut seen = HashSet::new();
    let mut float32_keys = guard.float32_keys.as_deref().unwrap_or_default().iter().peekable();
    if !keys.iter().zip(&guard.args).all(|(column, arg)| {
        let Some(WireCell::Text(old)) = original.get(column) else { return false };
        let float32 = float32_keys.next_if(|key| *key == column).is_some();
        seen.insert(column)
            && Some(column.as_str()) != update_column
            && guard.original.get(column) == original.get(column)
            && matches_key(arg.as_ref(), old, float32)
    }) || float32_keys.next().is_some()
    {
        return None;
    }
    let projection = if let Some(column) = update_column {
        if guard.original.len() != keys.len() + 1 || guard.original.get(column) != original.get(column) {
            return None;
        }
        keys.iter().map(|key| quote(key)).chain(std::iter::once(quote(column))).collect::<Vec<_>>().join(", ")
    } else {
        if guard.original != *original {
            return None;
        }
        "*".into()
    };
    let sql = guard.sql.strip_prefix(&format!("SELECT {projection} FROM {table} WHERE "))?.strip_suffix(" FOR UPDATE")?;
    let mut predicate = sql;
    for (index, (column, arg)) in keys.iter().zip(&guard.args).enumerate() {
        if index > 0 {
            predicate = predicate.strip_prefix(" AND ")?;
        }
        predicate = predicate.strip_prefix(&format!("{} = ", quote(column)))?;
        predicate = key_placeholder(predicate, arg.as_ref()?)?;
    }
    predicate.is_empty().then_some(sql)
}

fn key_placeholder<'a>(sql: &'a str, arg: &PlannedArg) -> Option<&'a str> {
    if let Some(rest) = sql.strip_prefix('?') {
        return Some(rest);
    }
    let PlannedArg::Text(value) = arg else { return None };
    for cast in ["CAST(? AS DATE)", "CAST(? AS DATETIME(6))", "CAST(? AS TIME(6))"] {
        if let Some(rest) = sql.strip_prefix(cast) {
            return Some(rest);
        }
    }
    let (scale, rest) = sql.strip_prefix("CAST(? AS DECIMAL(65,")?.split_once("))")?;
    let number = scale.parse::<u8>().ok()?;
    let value = value.trim();
    let value = value.strip_prefix(['+', '-']).unwrap_or(value);
    let (whole, fraction) = value.split_once('.').unwrap_or((value, ""));
    let exact_scale = fraction.trim_end_matches('0').len();
    (number <= 38
        && scale == number.to_string()
        && usize::from(number) == exact_scale
        && !(whole.is_empty() && fraction.is_empty())
        && whole.bytes().chain(fraction.bytes()).all(|byte| byte.is_ascii_digit()))
    .then_some(rest)
}

fn quote(name: &str) -> String {
    format!("`{}`", name.replace('`', "``"))
}

fn matches_text(arg: Option<&PlannedArg>, cell: &WireCell) -> bool {
    match (arg, cell) {
        (None, WireCell::Null(text)) => text.is_empty(),
        (Some(PlannedArg::Text(value)), WireCell::Text(expected)) => value == expected,
        _ => false,
    }
}

fn matches_key(arg: Option<&PlannedArg>, expected: &str, float32: bool) -> bool {
    match (arg, float32) {
        (Some(PlannedArg::Text(value)), false) => value == expected,
        (Some(PlannedArg::Number(value)), false) => matches_number(value, expected),
        (Some(PlannedArg::Number(value)), true) => expected.trim().parse::<f32>().is_ok_and(|expected| matches_float(value, f64::from(expected))),
        _ => false,
    }
}

fn matches_number(value: &serde_json::Number, expected: &str) -> bool {
    let expected = expected.trim();
    if expected == "-0" && value.as_f64().is_some_and(|value| value.to_bits() == (-0.0_f64).to_bits()) {
        return true;
    }
    if let Ok(expected) = expected.parse::<i64>() {
        return value.as_i64() == Some(expected);
    }
    if let Ok(expected) = expected.parse::<u64>() {
        return value.as_u64() == Some(expected);
    }
    // The Go encoder writes an integral float without a decimal point when it
    // can. Compare that spelling without rounding an integer reply to f64.
    if !expected.contains(['.', 'e', 'E']) {
        return false;
    }
    let Ok(expected) = expected.parse::<f64>() else { return false };
    matches_float(value, expected)
}

fn matches_float(value: &serde_json::Number, expected: f64) -> bool {
    if !expected.is_finite() {
        return false;
    }
    let integral = expected.fract() == 0. && expected.to_bits() != (-0.0_f64).to_bits();
    if let Some(value) = value.as_i64() {
        return integral && expected as i128 == i128::from(value);
    }
    if let Some(value) = value.as_u64() {
        return integral && expected as i128 == i128::from(value);
    }
    value.as_f64().is_some_and(|value| value.to_bits() == expected.to_bits())
}

#[cfg(test)]
mod tests {
    use super::super::{Engine, PlanReply};
    use super::*;
    use database::{Cell, Preview};
    use serde_json::json;

    fn relation() -> RemoteRelation {
        RemoteRelation { schema: "Inventory".into(), name: "part`s".into(), kind: "table".into() }
    }

    fn row() -> Preview {
        let text = |value: &str| Cell::Text { value: value.into(), complete: true };
        Preview {
            columns: vec!["amount".into(), "id` AND name".into(), "note".into()],
            rows: vec![vec![text("1.2500"), text("18446744073709551615"), Cell::Null]],
            more_rows: false,
            hidden_columns: 0,
        }
    }

    #[test]
    fn mysql_guard_checks_ordered_unsigned_and_decimal_keys_and_exact_sql() {
        let relation = relation();
        let draft = UpdateDraft::new(&row(), 0, 2, Some("")).unwrap();
        let table = "`Inventory`.`part``s`";
        let key = "`id`` AND name`";
        let predicate = format!("{key} = ? AND `amount` = CAST(? AS DECIMAL(65,2))");
        let update = format!("UPDATE {table} SET `note` = ? WHERE {predicate} AND `note` <=> ?");
        let guard = format!("SELECT {key}, `amount`, `note` FROM {table} WHERE {predicate} FOR UPDATE");
        let original = serde_json::to_value(&draft).unwrap()["original"].clone();
        let expected = json!({
            "change_digest": "a".repeat(64),
            "updates": [{
                "sql": update,
                "args": ["", u64::MAX, "1.2500", null],
                "guard": {
                    "sql": guard,
                    "args": [u64::MAX, "1.2500"],
                    "key_columns": ["id` AND name", "amount"],
                    "original": original
                }
            }]
        });
        let verify = |reply| serde_json::from_value::<PlanReply>(reply).unwrap().verify(Engine::Mysql, &relation, std::slice::from_ref(&draft));
        assert!(verify(expected.clone()).is_ok());

        let mut wrong = expected.clone();
        wrong["updates"][0]["guard"]["key_columns"] = json!(["amount", "id` AND name"]);
        assert!(matches!(verify(wrong), Err(ProbeError::InvalidResponse)));
        let mut wrong = expected.clone();
        wrong["updates"][0]["args"][1] = json!(u64::MAX - 1);
        wrong["updates"][0]["guard"]["args"][0] = json!(u64::MAX - 1);
        assert!(matches!(verify(wrong), Err(ProbeError::InvalidResponse)));
        let mut wrong = expected.clone();
        wrong["updates"][0]["sql"] = json!(update.replace("DECIMAL(65,2)", "DECIMAL(65,1)"));
        wrong["updates"][0]["guard"]["sql"] = json!(guard.replace("DECIMAL(65,2)", "DECIMAL(65,1)"));
        assert!(matches!(verify(wrong), Err(ProbeError::InvalidResponse)));
        let mut wrong = expected.clone();
        wrong["updates"][0]["sql"] = json!(update.replace("`Inventory`", "`Archive`"));
        assert!(matches!(verify(wrong), Err(ProbeError::InvalidResponse)));
        let mut wrong = expected;
        wrong["updates"][0]["args"][0] = serde_json::Value::Null;
        assert!(matches!(verify(wrong), Err(ProbeError::InvalidResponse)));
    }

    #[test]
    fn mysql_insert_keeps_column_order_default_and_null_distinct() {
        let relation = relation();
        let drafts = [
            UpdateDraft::insert(BTreeMap::from([("label".into(), Some(String::new())), ("note".into(), None)])).unwrap(),
            UpdateDraft::insert(BTreeMap::new()).unwrap(),
        ];
        let expected = json!({
            "change_digest": "b".repeat(64),
            "updates": [
                {"sql":"INSERT INTO `Inventory`.`part``s` (`note`, `label`) VALUES (?, ?)", "insert_columns":["note","label"], "args":[null,""]},
                {"sql":"INSERT INTO `Inventory`.`part``s` () VALUES ()", "args":[]}
            ]
        });
        let verify = |reply| serde_json::from_value::<PlanReply>(reply).unwrap().verify(Engine::Mysql, &relation, &drafts);
        assert!(verify(expected.clone()).is_ok());
        let mut wrong = expected.clone();
        wrong["updates"][0]["args"] = json!(["", null]);
        assert!(matches!(verify(wrong), Err(ProbeError::InvalidResponse)));
        let mut wrong = expected;
        wrong["updates"][1]["sql"] = json!("INSERT INTO `Inventory`.`part``s` DEFAULT VALUES");
        assert!(matches!(verify(wrong), Err(ProbeError::InvalidResponse)));
    }

    #[test]
    fn mysql_delete_requires_every_original_and_a_nonempty_guard() {
        let relation = relation();
        let draft = UpdateDraft::delete(&row(), 0).unwrap();
        let original = serde_json::to_value(&draft).unwrap()["original"].clone();
        let expected = json!({
            "change_digest":"c".repeat(64),
            "updates":[{
                "sql":"DELETE FROM `Inventory`.`part``s` WHERE `id`` AND name` = ?",
                "args":[u64::MAX],
                "guard":{
                    "sql":"SELECT * FROM `Inventory`.`part``s` WHERE `id`` AND name` = ? FOR UPDATE",
                    "args":[u64::MAX],
                    "key_columns":["id` AND name"],
                    "original":original}
            }]
        });
        let verify = |reply| serde_json::from_value::<PlanReply>(reply).unwrap().verify(Engine::Mysql, &relation, std::slice::from_ref(&draft));
        assert!(verify(expected.clone()).is_ok());
        let mut wrong = expected.clone();
        wrong["updates"][0]["guard"]["original"].as_object_mut().unwrap().remove("note");
        assert!(matches!(verify(wrong), Err(ProbeError::InvalidResponse)));
        let mut wrong = expected;
        wrong["updates"][0]["guard"]["key_columns"] = json!([]);
        assert!(matches!(verify(wrong), Err(ProbeError::InvalidResponse)));
    }

    #[test]
    fn typed_float_keys_compare_exactly_without_rounding_large_integers() {
        let check = |wire: &str, original: &str| matches_number(&serde_json::from_str(wire).unwrap(), original);
        assert!(check("18446744073709551615", "18446744073709551615"));
        assert!(!check("18446744073709551614", "18446744073709551615"));
        assert!(check("1000000", "1e+06"));
        assert!(check("-9223372036854775808", "-9.223372036854776e+18"));
        assert!(!check("9223372036854775807", "9.223372036854776e+18"));
        assert!(check("-0", "-0"));
        assert!(check("1.2345678901234567", "1.2345678901234567"));
        assert!(!check("1.234567890123457", "1.2345678901234567"));
        assert!(!check("1.25", "1.2500000001"));
    }

    #[test]
    fn mysql_promotes_only_declared_float32_guard_keys() {
        let relation = relation();
        let mut preview = row();
        preview.rows[0][0] = Cell::Text { value: "0.1".into(), complete: true };
        let draft = UpdateDraft::delete(&preview, 0).unwrap();
        let original = serde_json::to_value(&draft).unwrap()["original"].clone();
        let promoted = f64::from(0.1_f32);
        let expected = json!({
            "change_digest":"d".repeat(64),
            "updates":[{
                "sql":"DELETE FROM `Inventory`.`part``s` WHERE `amount` = ?",
                "args":[promoted],
                "guard":{
                    "sql":"SELECT * FROM `Inventory`.`part``s` WHERE `amount` = ? FOR UPDATE",
                    "args":[promoted],
                    "key_columns":["amount"],
                    "float32_keys":["amount"],
                    "original":original}
            }]
        });
        let verify = |reply| serde_json::from_value::<PlanReply>(reply).unwrap().verify(Engine::Mysql, &relation, std::slice::from_ref(&draft));
        assert!(verify(expected.clone()).is_ok());
        let mut wrong = expected.clone();
        wrong["updates"][0]["args"][0] = json!(0.1);
        wrong["updates"][0]["guard"]["args"][0] = json!(0.1);
        assert!(matches!(verify(wrong), Err(ProbeError::InvalidResponse)));
        let mut wrong = expected.clone();
        wrong["updates"][0]["guard"]["float32_keys"] = json!(["id` AND name"]);
        assert!(matches!(verify(wrong), Err(ProbeError::InvalidResponse)));
        let mut wrong = expected;
        wrong["updates"][0]["guard"].as_object_mut().unwrap().remove("float32_keys");
        assert!(matches!(verify(wrong), Err(ProbeError::InvalidResponse)));
    }
}
