//! Editor actions that the SQL text field shares with a code editor.

use gpui::actions;

actions!(editor, [IndentLine, OutdentLine, ToggleComment]);
