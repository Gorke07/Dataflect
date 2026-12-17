//! Undo and redo for extension code inputs.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

const MERGE_INTERVAL: Duration = Duration::from_millis(500);
const MAX_STEPS: usize = 64;
// A serialized CodeInput allows at most 4096 Unicode scalars (16 KiB).
const MAX_SNAPSHOT_BYTES: usize = 32 * 1024;

pub(super) struct EditSnapshot {
    pub text: String,
    pub cursor: usize,
    pub anchor: Option<usize>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum EditGroup {
    Atomic,
    Typing,
    Backspace,
    Delete,
    Composition,
    CompositionContinuation,
}

#[derive(Default)]
pub(super) struct EditHistory {
    undo: VecDeque<EditSnapshot>,
    redo: VecDeque<EditSnapshot>,
    group: Option<(EditGroup, Instant)>,
}

impl EditHistory {
    pub(super) fn record(&mut self, before: EditSnapshot, group: EditGroup, now: Instant) {
        self.redo.clear();
        let merge =
            self.group.is_some_and(|(previous, last)| previous == group && now.checked_duration_since(last).is_some_and(|interval| interval <= MERGE_INTERVAL));
        self.group = matches!(group, EditGroup::Typing | EditGroup::Backspace | EditGroup::Delete).then_some((group, now));
        if !merge && group != EditGroup::CompositionContinuation {
            Self::push(&mut self.undo, before);
        }
    }

    pub(super) fn break_group(&mut self) {
        self.group = None;
    }

    pub(super) fn clear(&mut self) {
        *self = Self::default();
    }

    pub(super) fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub(super) fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    pub(super) fn undo(&mut self, current: EditSnapshot) -> Option<EditSnapshot> {
        self.break_group();
        let previous = self.undo.pop_back()?;
        Self::push(&mut self.redo, current);
        Some(previous)
    }

    pub(super) fn redo(&mut self, current: EditSnapshot) -> Option<EditSnapshot> {
        self.break_group();
        let next = self.redo.pop_back()?;
        Self::push(&mut self.undo, current);
        Some(next)
    }

    fn push(stack: &mut VecDeque<EditSnapshot>, snapshot: EditSnapshot) {
        if snapshot.text.capacity() > MAX_SNAPSHOT_BYTES {
            // Older snapshots cannot be reached by stepping through this state.
            stack.clear();
            return;
        }
        if stack.len() == MAX_STEPS {
            stack.pop_front();
        }
        stack.push_back(snapshot);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(text: impl Into<String>) -> EditSnapshot {
        let text = text.into();
        EditSnapshot { cursor: text.len(), text, anchor: None }
    }

    #[test]
    fn repeated_edits_coalesce_until_a_pause_group_change_or_movement() {
        let mut history = EditHistory::default();
        let now = Instant::now();
        let at = |ms| now + Duration::from_millis(ms);
        history.record(snapshot(""), EditGroup::Typing, at(0));
        history.record(snapshot("a"), EditGroup::Typing, at(500));
        history.record(snapshot("ab"), EditGroup::Typing, at(1001));
        history.record(snapshot("abc"), EditGroup::Backspace, at(1002));
        history.record(snapshot("ab"), EditGroup::Backspace, at(1003));
        history.record(snapshot("a"), EditGroup::Delete, at(1004));
        history.record(snapshot(""), EditGroup::Delete, at(1005));
        history.break_group();
        history.record(snapshot(""), EditGroup::Delete, at(1006));

        let mut current = snapshot("");
        for expected in ["", "a", "abc", "ab", ""] {
            current = history.undo(current).unwrap();
            assert_eq!(current.text, expected);
        }
        assert!(!history.can_undo());
    }

    #[test]
    fn undo_redo_restore_selection_and_fresh_edits_remove_the_redo_branch() {
        let mut history = EditHistory::default();
        let now = Instant::now();
        let reverse_selection = EditSnapshot { text: "a😀b".into(), cursor: 1, anchor: Some(5) };
        history.record(reverse_selection, EditGroup::Atomic, now);
        let previous = history.undo(snapshot("ab")).unwrap();
        assert_eq!((previous.text.as_str(), previous.cursor, previous.anchor), ("a😀b", 1, Some(5)));
        assert!(history.can_redo());
        let next = history.redo(previous).unwrap();
        assert_eq!((next.text.as_str(), next.cursor, next.anchor), ("ab", 2, None));
        assert!(!history.can_redo());

        let previous = history.undo(next).unwrap();
        history.record(previous, EditGroup::Typing, now);
        assert!(history.redo(snapshot("ağb")).is_none());
        assert!(history.can_undo());
        history.clear();
        assert!(!history.can_undo() && !history.can_redo());
    }

    #[test]
    fn composition_updates_keep_only_the_initial_snapshot() {
        let mut history = EditHistory::default();
        let now = Instant::now();
        history.record(snapshot(""), EditGroup::Typing, now);
        history.record(snapshot("x"), EditGroup::Composition, now);
        history.record(snapshot("xw"), EditGroup::CompositionContinuation, now);
        history.record(snapshot("xwo"), EditGroup::CompositionContinuation, now + Duration::from_secs(2));
        history.record(snapshot("x語"), EditGroup::Typing, now + Duration::from_secs(2));

        let mut current = snapshot("x語x");
        for expected in ["x語", "x", ""] {
            current = history.undo(current).unwrap();
            assert_eq!(current.text, expected);
        }
        assert!(!history.can_undo());
    }

    #[test]
    fn bounds_older_steps_and_does_not_keep_an_oversized_redo_value() {
        let mut history = EditHistory::default();
        let now = Instant::now();
        for n in 0..=MAX_STEPS {
            history.record(snapshot(n.to_string()), EditGroup::Atomic, now);
        }
        assert_eq!(history.undo(snapshot("x".repeat(MAX_SNAPSHOT_BYTES + 1))).unwrap().text, MAX_STEPS.to_string());
        assert!(!history.can_redo());
        for n in (1..MAX_STEPS).rev() {
            assert_eq!(history.undo(snapshot("current")).unwrap().text, n.to_string());
        }
        assert!(!history.can_undo());

        history.record(snapshot("old"), EditGroup::Atomic, now);
        history.record(snapshot("x".repeat(MAX_SNAPSHOT_BYTES + 1)), EditGroup::Atomic, now);
        assert!(!history.can_undo() && !history.can_redo());
    }
}
