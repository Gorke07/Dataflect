//! Line edits for the extension SQL editor.

use std::ops::Range;

const INDENT: &str = "    ";
const COMMENT: &str = "-- ";

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum LineOperation {
    Indent,
    Outdent,
    ToggleComment,
}

pub(super) struct LineEdit {
    pub range: Range<usize>,
    pub replacement: String,
    pub cursor: usize,
    pub anchor: Option<usize>,
}

struct PrefixEdit {
    at: usize,
    remove: usize,
    insert: &'static str,
}

pub(super) fn edit_lines(text: &str, cursor: usize, anchor: Option<usize>, operation: LineOperation) -> Option<LineEdit> {
    if !text.is_char_boundary(cursor) || anchor.is_some_and(|anchor| !text.is_char_boundary(anchor)) {
        return None;
    }
    let anchor_or_cursor = anchor.unwrap_or(cursor);
    let (low, high) = (cursor.min(anchor_or_cursor), cursor.max(anchor_or_cursor));
    let start = text[..low].rfind('\n').map_or(0, |newline| newline + 1);
    let end = if low < high && text.as_bytes()[high - 1] == b'\n' {
        // A selection ending before the first character of a line does not include that line.
        high - 1
    } else {
        text[high..].find('\n').map_or(text.len(), |newline| high + newline)
    };
    let mut at = start;
    let lines: Vec<_> = text[start..end]
        .split('\n')
        .map(|line| {
            let start = at;
            at += line.len() + 1;
            let line = if text.as_bytes().get(at - 1) == Some(&b'\n') { line.strip_suffix('\r').unwrap_or(line) } else { line };
            (start, line)
        })
        .collect();
    let include_comment = |line: &str| lines.len() == 1 || !line.trim().is_empty();
    let remove_comments = operation == LineOperation::ToggleComment
        && lines.iter().filter(|(_, line)| include_comment(line)).all(|(_, line)| comment_prefix_len(comment_body(line)).is_some());

    let edits: Vec<_> = lines
        .iter()
        .filter_map(|&(at, line)| match operation {
            LineOperation::Indent => Some(PrefixEdit { at, remove: 0, insert: INDENT }),
            LineOperation::Outdent => {
                let remove = if line.starts_with('\t') { 1 } else { line.bytes().take(INDENT.len()).take_while(|&ch| ch == b' ').count() };
                (remove > 0).then_some(PrefixEdit { at, remove, insert: "" })
            }
            LineOperation::ToggleComment if include_comment(line) => {
                let body = comment_body(line);
                let at = at + line.len() - body.len();
                if remove_comments {
                    Some(PrefixEdit { at, remove: comment_prefix_len(body)?, insert: "" })
                } else {
                    Some(PrefixEdit { at, remove: 0, insert: COMMENT })
                }
            }
            LineOperation::ToggleComment => None,
        })
        .collect();
    let first = edits.first()?.at;
    let last = edits.last()?;
    let mut replacement = String::new();
    let mut copied = first;
    for edit in &edits {
        replacement.push_str(&text[copied..edit.at]);
        replacement.push_str(edit.insert);
        copied = edit.at + edit.remove;
    }
    // A selection that begins at an inserted prefix must include it. In
    // particular, running selected SQL must keep a newly added comment marker.
    let map = |at| mapped_offset(at, low < high && at == low, &edits);
    let mapped_cursor = map(cursor);
    let mapped_anchor = anchor.map(map).filter(|&at| at != mapped_cursor);
    Some(LineEdit { range: first..last.at + last.remove, replacement, cursor: mapped_cursor, anchor: mapped_anchor })
}

fn comment_body(line: &str) -> &str {
    line.trim_start_matches([' ', '\t'])
}

fn comment_prefix_len(line: &str) -> Option<usize> {
    let rest = line.strip_prefix("--")?;
    match rest.as_bytes().first() {
        None => Some(2),
        Some(b' ' | b'\t') => Some(3),
        // MySQL requires whitespace or end of line after the two dashes.
        _ => None,
    }
}

fn mapped_offset(offset: usize, before_insert: bool, edits: &[PrefixEdit]) -> usize {
    let mut mapped = offset;
    for edit in edits {
        if offset < edit.at || (offset == edit.at && before_insert) {
            break;
        }
        mapped = mapped - (offset - edit.at).min(edit.remove) + edit.insert.len();
    }
    mapped
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apply(text: &str, edit: LineEdit) -> (String, usize, Option<usize>) {
        let mut text = text.to_owned();
        text.replace_range(edit.range, &edit.replacement);
        (text, edit.cursor, edit.anchor)
    }

    #[test]
    fn selection_at_the_start_of_sql_includes_the_inserted_comment_marker() {
        let sql = "  SELECT 1;\nSELECT 2;";
        let next_line = sql.find('\n').unwrap() + 1;
        for (cursor, anchor) in [(2, next_line), (next_line, 2)] {
            let (commented, cursor, anchor) = apply(sql, edit_lines(sql, cursor, Some(anchor), LineOperation::ToggleComment).unwrap());
            let anchor = anchor.unwrap();
            assert_eq!(&commented[cursor.min(anchor)..cursor.max(anchor)], "-- SELECT 1;\n");
        }
    }

    #[test]
    fn indentation_preserves_crlf_unicode_selection_edges_and_next_line() {
        let text = "αβ\r\n\téx\r\nSELECT c";
        let edge = text.find("SELECT").unwrap();
        for (cursor, anchor) in [(2, edge), (edge, 2)] {
            let (indented, new_cursor, new_anchor) = apply(text, edit_lines(text, cursor, Some(anchor), LineOperation::Indent).unwrap());
            assert_eq!(indented, "    αβ\r\n    \téx\r\nSELECT c");
            let expected = if cursor < anchor { (cursor + 4, anchor + 8) } else { (cursor + 8, anchor + 4) };
            assert_eq!((new_cursor, new_anchor.unwrap()), expected);
            let unindented = edit_lines(&indented, new_cursor, new_anchor, LineOperation::Outdent).unwrap();
            assert_eq!(apply(&indented, unindented), (text.into(), cursor, Some(anchor)));
        }
    }

    #[test]
    fn outdent_removes_one_tab_or_up_to_four_spaces_and_collapses_removed_edges() {
        let text = "\t  α\n  β\n     γ";
        let (outdented, cursor, anchor) = apply(text, edit_lines(text, text.len(), Some(1), LineOperation::Outdent).unwrap());
        assert_eq!((outdented.as_str(), cursor, anchor), ("  α\nβ\n γ", outdented.len(), Some(0)));
        let text = "    SELECT 1";
        assert_eq!(apply(text, edit_lines(text, 1, Some(3), LineOperation::Outdent).unwrap()), ("SELECT 1".into(), 0, None));
        assert!(edit_lines("SELECT 1", 0, None, LineOperation::Outdent).is_none());
    }

    #[test]
    fn toggling_mixed_comments_twice_restores_existing_markers_and_skips_blank_lines() {
        let text = "  -- existing\r\n \t\r\n\tα\r\n--1";
        let (commented, cursor, anchor) = apply(text, edit_lines(text, text.len(), Some(0), LineOperation::ToggleComment).unwrap());
        assert_eq!(commented, "  -- -- existing\r\n \t\r\n\t-- α\r\n-- --1");
        assert_eq!(apply(&commented, edit_lines(&commented, cursor, anchor, LineOperation::ToggleComment).unwrap()), (text.into(), text.len(), Some(0)));
        assert_eq!(apply("  --\tSELECT", edit_lines("  --\tSELECT", 11, None, LineOperation::ToggleComment).unwrap()), ("  SELECT".into(), 8, None));
    }

    #[test]
    fn single_blank_can_be_commented_and_invalid_offsets_are_ignored() {
        let (text, cursor, anchor) = apply("", edit_lines("", 0, None, LineOperation::ToggleComment).unwrap());
        assert_eq!((text.as_str(), cursor, anchor), ("-- ", 3, None));
        assert_eq!(apply(&text, edit_lines(&text, cursor, anchor, LineOperation::ToggleComment).unwrap()), ("".into(), 0, None));
        assert!(edit_lines(" \n\t", 3, Some(0), LineOperation::ToggleComment).is_none());
        assert!(edit_lines("α", 1, None, LineOperation::Indent).is_none());
        assert!(edit_lines("α", 0, Some(3), LineOperation::Indent).is_none());
    }
}
