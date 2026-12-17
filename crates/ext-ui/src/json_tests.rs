//! The JSON form extensions send (`response.view`) and receive (`request.ui-event`), and the reference page that
//! documents it (docs/extensions/reference/ui.md).

use crate::tests::every_element;
use crate::*;

#[test]
fn every_element_round_trips_as_json() {
    let view = every_element();
    let json = encode_json(&view);
    assert_eq!(decode_json(&json).unwrap(), view);
    // Kinds and tones by the names authors read in the reference.
    assert!(json.contains(r#""text-input":"#) && json.contains(r#""tone":"warning""#), "{json}");
    // Image bytes travel as base64.
    assert!(json.contains(r#""bytes":"iVBORw==""#), "{json}");
}

#[test]
fn optional_properties_may_be_left_out() {
    let json = r#"{"element": {"column": {}}, "children": [
        {"element": {"text": {"text": "Hello"}}},
        {"key": "go", "element": {"button": {"label": "Go", "tone": "accent"}}},
        {"element": "divider"}
    ]}"#;
    let view = decode_json(json).unwrap();
    assert_eq!(view.children.len(), 3);
    assert_eq!(view.children[1].element, Element::Button { label: "Go".into(), icon: None, tone: Tone::Accent, disabled: false, hint: None, selected: false });
}

#[test]
fn json_mistakes_are_refused_with_a_reason() {
    let malformed = |json: &str| match decode_json(json) {
        Err(DecodeError::Malformed(e)) => e,
        other => panic!("{json} should be malformed, got {other:?}"),
    };
    assert!(malformed(r#"{"element": {"buton": {"label": "Go"}}}"#).contains("buton"));
    assert!(malformed(r#"{"element": {"button": {"label": "Go", "colour": "red"}}}"#).contains("colour"));
    assert!(malformed(r#"{"element": {"text": {"text": "a"}}, "kids": []}"#).contains("kids"));
    assert!(malformed(r#"{"element": {"image": {"source": {"bytes": "!!"}, "alt": ""}}}"#).contains("base64"));
    // Deep JSON stops in the parser, before anything recurses far.
    let deep = format!("{}{}{}", r#"{"element": {"column": {}}, "children": ["#.repeat(500), r#"{"element": "divider"}"#, "]}".repeat(500));
    assert!(malformed(&deep).contains("recursion"));
    // Well formed but too deep for a view.
    let nested = format!("{}{}{}", r#"{"element": {"column": {}}, "children": ["#.repeat(40), r#"{"element": "divider"}"#, "]}".repeat(40));
    assert!(matches!(decode_json(&nested), Err(DecodeError::Invalid(_))));
    // The size cap comes first.
    assert!(matches!(decode_json(&" ".repeat(ext_manifest::limits::UI_VIEW_BYTES + 1)), Err(DecodeError::TooLarge(_))));
}

#[test]
fn events_are_json_with_kebab_case_names() {
    let e = Event::Expand { path: vec!["projects".into()], item: Some("web".into()), page: PageToken("p2".into()) };
    assert_eq!(e.to_json(), r#"{"expand":{"path":["projects"],"item":"web","page":"p2"}}"#);
    assert_eq!(Event::from_json(&e.to_json()).unwrap(), e);
    let c = Event::Change { path: vec!["preview".into()], value: Value::Checked(true) };
    assert_eq!(c.to_json(), r#"{"change":{"path":["preview"],"value":{"checked":true}}}"#);
}


/// New properties are written only when set, so a tree that does not use them is what it was before API 1.4.
#[test]
fn a_tree_without_new_fields_serializes_as_before() {
    let json = r#"{"element":{"column":{"gap":1,"pad":0}},"children":[{"key":"go","element":{"button":{"label":"Go","icon":null,"tone":"accent","disabled":false}}},{"key":"name","element":{"text-input":{"label":"Name","placeholder":"","value":"web","multiline":false,"disabled":false}}},{"key":"t","element":{"table":{"label":"T","columns":["A"],"selection":"many"}},"children":[{"key":"r","element":{"row":{"gap":1,"pad":0}},"children":[{"element":{"text":{"text":"a","tone":"neutral"}}}]}]},{"key":"c","element":{"checkbox":{"label":"C","checked":true,"disabled":false}}},{"key":"s","element":{"select":{"label":"S","options":[{"key":"a","label":"A"}],"selected":null,"disabled":false}}}]}"#;
    let view = decode_json(json).unwrap();
    assert_eq!(encode_json(&view), json);
    // The binary form still carries every field.
    assert_eq!(decode(&encode(&view)).unwrap(), view);
}

#[test]
fn hint_selected_and_row_actions_round_trip() {
    let json = r#"{"element":{"column":{"gap":1,"pad":0}},"children":[{"key":"go","element":{"button":{"label":"Go","icon":null,"tone":"neutral","disabled":false,"hint":"Runs the query","selected":true}}},{"key":"name","element":{"text-input":{"label":"Name","placeholder":"","value":"","multiline":false,"disabled":false,"hint":"Letters only"}}},{"key":"c","element":{"checkbox":{"label":"C","checked":false,"disabled":false,"hint":"Keeps the lock"}}},{"key":"s","element":{"select":{"label":"S","options":[{"key":"a","label":"A"}],"selected":null,"disabled":false,"hint":"Pick one"}}},{"key":"t","element":{"table":{"label":"T","columns":["A"],"selection":"many","row-actions":[{"key":"inspect","label":"Inspect"},{"key":"drop","label":"Drop"}]}}}]}"#;
    let view = decode_json(json).unwrap();
    validate(&view).unwrap();
    assert_eq!(
        view.children[0].element,
        Element::Button { label: "Go".into(), icon: None, tone: Tone::Neutral, disabled: false, hint: Some("Runs the query".into()), selected: true }
    );
    let Element::Table { row_actions, .. } = &view.children[4].element else { panic!("a table") };
    assert_eq!(row_actions.iter().map(|c| c.key.as_str()).collect::<Vec<_>>(), ["inspect", "drop"]);
    assert_eq!(encode_json(&view), json);
    assert_eq!(decode(&encode(&view)).unwrap(), view);
    assert_eq!(decode_json(&encode_json(&view)).unwrap(), view);
}

#[test]
fn row_action_and_cancel_events_round_trip() {
    let row_action = r#"{"row-action":{"path":["grid"],"action":"inspect","rows":["7"]}}"#;
    let event = Event::RowAction { path: vec!["grid".into()], action: "inspect".into(), rows: vec!["7".into()] };
    assert_eq!(Event::from_json(row_action).unwrap(), event);
    assert_eq!(event.to_json(), row_action);
    let cancel = r#"{"cancel":{"path":[]}}"#;
    assert_eq!(Event::from_json(cancel).unwrap(), Event::Cancel { path: vec![] });
    assert_eq!(Event::Cancel { path: vec![] }.to_json(), cancel);
}
