//! The two forms of a tree. Binary (postcard): its nodes in pre-order, each with its number of children; flat, so a
//! hostile frame cannot make the decoder recurse, and the nesting depth is refused while the tree is rebuilt. JSON (what
//! extensions send in `response.view`): nested, `{"key": …, "element": {…}, "children": [ … ]}`, as authors and SDKs
//! write it; serde_json refuses nesting deeper than 128 levels before the stack is at risk, and `validate` refuses a
//! tree deeper than `limits::UI_DEPTH` elements.

use ext_manifest::limits;
use serde::de::Error as _;
use serde::ser::SerializeSeq;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::{Choice, Element, IconName, Key, Node, Selection, Tone};

#[derive(Serialize)]
struct FlatRef<'a> {
    key: &'a Option<Key>,
    element: &'a Element,
    children: u32,
}

#[derive(Deserialize)]
struct Flat {
    key: Option<Key>,
    element: Element,
    children: u32,
}

/// One node in the JSON form.
#[derive(Serialize)]
struct NestedRef<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    key: &'a Option<Key>,
    element: JsonElement<'a>,
    #[serde(skip_serializing_if = "<[Node]>::is_empty")]
    children: &'a [Node],
}

/// An element in the JSON form. Properties added after API 1.0 (`hint`, `selected`, `row-actions`) are written only when
/// set, so a view that does not use them is the JSON it was, and an older host that refuses unknown properties still
/// reads it. Serde cannot skip them in `Element` itself: the binary form is positional and needs every field. So the
/// five elements that have them are written here, in the order `Element` declares their fields.
struct JsonElement<'a>(&'a Element);

fn unset(b: &bool) -> bool {
    !*b
}

#[derive(Serialize)]
#[serde(rename_all = "kebab-case")]
enum Late<'a> {
    Button {
        label: &'a String,
        icon: &'a Option<IconName>,
        tone: &'a Tone,
        disabled: &'a bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        hint: &'a Option<String>,
        #[serde(skip_serializing_if = "unset")]
        selected: &'a bool,
    },
    TextInput {
        label: &'a String,
        placeholder: &'a String,
        value: &'a String,
        multiline: &'a bool,
        disabled: &'a bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        hint: &'a Option<String>,
    },
    Checkbox {
        label: &'a String,
        checked: &'a bool,
        disabled: &'a bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        hint: &'a Option<String>,
    },
    Select {
        label: &'a String,
        options: &'a Vec<Choice>,
        selected: &'a Option<Key>,
        disabled: &'a bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        hint: &'a Option<String>,
    },
    Table {
        label: &'a String,
        columns: &'a Vec<String>,
        selection: &'a Selection,
        #[serde(rename = "row-actions", skip_serializing_if = "<[Choice]>::is_empty")]
        row_actions: &'a [Choice],
    },
}

impl Serialize for JsonElement<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            Element::Button { label, icon, tone, disabled, hint, selected } => Late::Button { label, icon, tone, disabled, hint, selected }.serialize(s),
            Element::TextInput { label, placeholder, value, multiline, disabled, hint } => {
                Late::TextInput { label, placeholder, value, multiline, disabled, hint }.serialize(s)
            }
            Element::Checkbox { label, checked, disabled, hint } => Late::Checkbox { label, checked, disabled, hint }.serialize(s),
            Element::Select { label, options, selected, disabled, hint } => Late::Select { label, options, selected, disabled, hint }.serialize(s),
            Element::Table { label, columns, selection, row_actions } => Late::Table { label, columns, selection, row_actions }.serialize(s),
            other => other.serialize(s),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Nested {
    #[serde(default)]
    key: Option<Key>,
    element: Element,
    #[serde(default)]
    children: Vec<Node>,
}

impl Serialize for Node {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        if s.is_human_readable() {
            return NestedRef { key: &self.key, element: JsonElement(&self.element), children: &self.children }.serialize(s);
        }
        let mut seq = s.serialize_seq(Some(self.count()))?;
        let mut stack = vec![self];
        while let Some(n) = stack.pop() {
            let children = u32::try_from(n.children.len()).map_err(|_| serde::ser::Error::custom("too many children"))?;
            seq.serialize_element(&FlatRef { key: &n.key, element: &n.element, children })?;
            stack.extend(n.children.iter().rev());
        }
        seq.end()
    }
}

impl<'de> Deserialize<'de> for Node {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Node, D::Error> {
        if d.is_human_readable() {
            let n = Nested::deserialize(d)?;
            return Ok(Node { key: n.key, element: n.element, children: n.children });
        }
        build(Vec::<Flat>::deserialize(d)?).map_err(D::Error::custom)
    }
}

/// Decode one tree from `bytes`, with readable errors (postcard drops the text of custom serde errors).
pub(crate) fn decode(bytes: &[u8]) -> Result<Node, String> {
    let (flat, rest) = postcard::take_from_bytes::<Vec<Flat>>(bytes).map_err(|e| e.to_string())?;
    if !rest.is_empty() {
        return Err(format!("{} bytes after the view", rest.len()));
    }
    build(flat)
}

fn build(flat: Vec<Flat>) -> Result<Node, String> {
    let mut items = flat.into_iter();
    let mut open: Vec<(Node, u32)> = Vec::new();
    loop {
        // Close every node that has all its children, attaching it to its parent.
        while let Some((_, 0)) = open.last() {
            let (done, _) = open.pop().expect("checked by the loop condition");
            match open.last_mut() {
                Some((parent, remaining)) => {
                    parent.children.push(done);
                    *remaining -= 1;
                }
                None if items.as_slice().is_empty() => return Ok(done),
                None => return Err(format!("{} nodes after the root", items.len())),
            }
        }
        let Some(f) = items.next() else {
            return Err(if open.is_empty() { "the view is empty".into() } else { "the view ends before all children are given".into() });
        };
        if open.len() >= limits::UI_DEPTH {
            return Err(format!("nested deeper than {} levels", limits::UI_DEPTH));
        }
        open.push((Node { key: f.key, element: f.element, children: Vec::new() }, f.children));
    }
}

/// `ImageSource::Bytes`: base64 in JSON, raw bytes in postcard.
pub(crate) mod bytes {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use serde::de::Error as _;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(b: &[u8], s: S) -> Result<S::Ok, S::Error> {
        if s.is_human_readable() { s.serialize_str(&STANDARD.encode(b)) } else { s.serialize_bytes(b) }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        if d.is_human_readable() {
            let text = String::deserialize(d)?;
            STANDARD.decode(text.as_bytes()).map_err(|e| D::Error::custom(format!("the image is not base64: {e}")))
        } else {
            Vec::<u8>::deserialize(d)
        }
    }
}
