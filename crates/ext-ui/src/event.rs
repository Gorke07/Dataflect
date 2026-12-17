//! What the user did in a view, sent from the host to the extension. `path` is the element's `KeyPath`.

use std::ops::Range;

use serde::{Deserialize, Serialize};

use crate::{Key, KeyPath, PageToken};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Event {
    /// A button was pressed (click, Enter or Space).
    Click { path: KeyPath },
    /// A text-input, checkbox or select changed. Text inputs send this when the user pauses or leaves the field, not on
    /// every keystroke.
    Change { path: KeyPath, value: Value },
    /// Enter in a single-line text input, or Cmd/Ctrl+Enter in a multiline input.
    Submit {
        path: KeyPath,
        text: String,
        /// A partial code input selection as a half-open UTF-8 byte range in `text`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        selection: Option<Range<usize>>,
    },
    /// The selected rows of a list, table or tree, all of them.
    Select { path: KeyPath, rows: Vec<Key> },
    /// Load the next page of a tree level: of the item `item`, or of the top level when none. `page` is the token
    /// from that level's `more`.
    Expand { path: KeyPath, item: Option<Key>, page: PageToken },
    /// A link without a URL was activated.
    Link { path: KeyPath },
    /// A row action of a table was chosen, for the row it was chosen on or, when that row is selected, for every selected
    /// row. `action` is the key of one of the table's `row-actions`. Needs API 1.4.
    RowAction { path: KeyPath, action: Key, rows: Vec<Key> },
    /// Escape was pressed and nothing in the view took it. `path` is the focused control's path, or the view's root
    /// (`[]`) when nothing in the view has focus. Needs API 1.4.
    Cancel { path: KeyPath },
    /// Cmd/Ctrl+Shift+Enter in a SQL code input.
    SubmitAtCursor {
        path: KeyPath,
        text: String,
        /// The caret's UTF-8 byte offset in the full `text`. For a selection this is the moving endpoint.
        cursor: usize,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Value {
    Text(String),
    Checked(bool),
    Choice(Key),
}

impl Event {
    /// The JSON form the extension gets in `request.ui-event` (reference/ui.md): `{"click": {"path": ["deploy"]}}`.
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("an event always serializes")
    }

    pub fn from_json(s: &str) -> Result<Event, String> {
        serde_json::from_str(s).map_err(|e| e.to_string())
    }
}
