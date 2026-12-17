//! The adjustable division between the native SQL editor and its results.

use std::cell::Cell;
use std::rc::Rc;

use gpui::{Context, FocusHandle, IntoElement, Pixels, canvas, prelude::*, px};

use crate::a11y_controls::Range;

pub(super) const SASH_HEIGHT: Pixels = px(9.);
pub(super) const EDITOR_PADDING: Pixels = px(7.);
pub(super) const EDITOR_GAP: Pixels = px(5.);
const DEFAULT_EDITOR: Pixels = px(184.);
const DEFAULT_BODY: Pixels = px(440.);
const MIN_EDITOR: Pixels = px(96.);
const MIN_RESULTS: Pixels = px(172.);
const MIN_COMPACT_RESULTS: Pixels = px(96.);
const STEP: Pixels = px(16.);

pub(super) struct ResultsSplit {
    focus: FocusHandle,
    preferred_editor: Option<Pixels>,
    body_height: Rc<Cell<Pixels>>,
    toolbar_height: Rc<Cell<Pixels>>,
    drag: Option<Drag>,
}

#[derive(Clone, Copy)]
struct Drag {
    start_y: Pixels,
    start_height: Pixels,
}

impl ResultsSplit {
    pub(super) fn new<T: 'static>(cx: &Context<T>) -> Self {
        Self { focus: cx.focus_handle(), preferred_editor: None, body_height: Rc::new(Cell::new(DEFAULT_BODY)), toolbar_height: Rc::default(), drag: None }
    }

    pub(super) fn focus(&self) -> &FocusHandle {
        &self.focus
    }

    /// Add this to the relative parent containing both panes and their divider.
    pub(super) fn body_probe<T: 'static>(&self, cx: &Context<T>) -> impl IntoElement {
        height_probe(self.body_height.clone(), cx)
    }

    /// Measure the actual height of the wrapping action bar in its relative parent.
    pub(super) fn toolbar_probe<T: 'static>(&self, cx: &Context<T>) -> impl IntoElement {
        height_probe(self.toolbar_height.clone(), cx)
    }

    fn limits(&self) -> (Pixels, Pixels) {
        editor_limits(self.body_height.get(), self.toolbar_height.get())
    }

    pub(super) fn editor_height(&self) -> Pixels {
        let (min, max) = self.limits();
        let automatic = (self.body_height.get() * 0.32).round().clamp(DEFAULT_EDITOR, px(600.));
        self.preferred_editor.unwrap_or(automatic).clamp(min, max)
    }

    pub(super) fn range(&self) -> Range {
        let (min, max) = self.limits();
        let units = |value: Pixels| f64::from(value / px(1.));
        Range { value: units(self.editor_height()), min: units(min), max: units(max), step: units(STEP) }
    }

    pub(super) fn set_height(&mut self, value: f64) -> bool {
        if !value.is_finite() {
            return false;
        }
        let range = self.range();
        self.set_editor_height(px(value.clamp(range.min, range.max) as f32))
    }

    /// Returns whether a recognized resize key changed the divider.
    pub(super) fn adjust(&mut self, key: &str, shift: bool) -> Option<bool> {
        let (min, max) = self.limits();
        let step = if shift { STEP * 2. } else { STEP };
        let height = match key {
            "up" => self.editor_height() - step,
            "down" => self.editor_height() + step,
            "home" => min,
            "end" => max,
            _ => return None,
        };
        Some(self.set_editor_height(height))
    }

    pub(super) fn begin(&mut self, y: Pixels) {
        self.drag = Some(Drag { start_y: y, start_height: self.editor_height() });
    }

    pub(super) fn drag_to(&mut self, y: Pixels) -> bool {
        let Some(drag) = self.drag else { return false };
        self.set_editor_height(drag.start_height + (y - drag.start_y))
    }

    pub(super) fn end(&mut self, y: Pixels) -> bool {
        let changed = self.drag_to(y);
        self.drag = None;
        changed
    }

    fn set_editor_height(&mut self, value: Pixels) -> bool {
        let (min, max) = self.limits();
        let height = value.clamp(min, max);
        if self.editor_height() == height {
            return false;
        }
        self.preferred_editor = Some(height);
        true
    }
}

/// A drag may cross controls that occlude the parent hitbox.
pub(super) fn drag_events<T: 'static>(cx: &Context<T>, active: impl Fn(&mut T) -> Option<&mut ResultsSplit> + Copy + 'static) -> impl IntoElement {
    let owner = cx.entity().downgrade();
    canvas(
        |_, _, _| (),
        move |_, (), window, _| {
            let moving = owner.clone();
            window.on_mouse_event(move |event: &gpui::MouseMoveEvent, phase, _, cx| {
                if phase == gpui::DispatchPhase::Capture && event.pressed_button == Some(gpui::MouseButton::Left) {
                    moving
                        .update(cx, |page, cx| {
                            if active(page).is_some_and(|split| split.drag_to(event.position.y)) {
                                cx.notify();
                            }
                        })
                        .ok();
                }
            });
            window.on_mouse_event(move |event: &gpui::MouseUpEvent, phase, _, cx| {
                if phase == gpui::DispatchPhase::Capture && event.button == gpui::MouseButton::Left {
                    owner
                        .update(cx, |page, cx| {
                            if active(page).is_some_and(|split| split.end(event.position.y)) {
                                cx.notify();
                            }
                        })
                        .ok();
                }
            });
        },
    )
    .absolute()
}

fn height_probe<T: 'static>(measured: Rc<Cell<Pixels>>, cx: &Context<T>) -> impl IntoElement {
    let owner = cx.entity().downgrade();
    canvas(
        move |bounds, _, cx| {
            let height = bounds.size.height;
            if measured.replace(height) != height {
                cx.defer(move |cx| {
                    owner.update(cx, |_, cx| cx.notify()).ok();
                });
            }
        },
        |_, (), _, _| {},
    )
    .absolute()
    .size_full()
}

fn editor_limits(body: Pixels, toolbar: Pixels) -> (Pixels, Pixels) {
    let available = (body - SASH_HEIGHT).max(px(0.));
    let min_editor = MIN_EDITOR.max(toolbar + EDITOR_PADDING * 2. + EDITOR_GAP + px(crate::input::DATABASE_SQL_MIN_VIEW_HEIGHT));
    if available >= min_editor + MIN_RESULTS {
        (min_editor, available - MIN_RESULTS)
    } else {
        // Preserve the editable line plus the toolbar before reducing either pane further.
        let line = toolbar + EDITOR_PADDING * 2. + EDITOR_GAP + px(crate::input::DATABASE_SQL_MIN_VIEW_HEIGHT);
        let reserve = MIN_COMPACT_RESULTS.min((available - line).max(px(0.)));
        let editor = min_editor.min(available - reserve);
        (editor, editor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn divider_reserves_room_for_results_and_adapts_to_short_windows() {
        assert_eq!(editor_limits(px(440.), px(24.)), (px(96.), px(259.)));
        assert_eq!(editor_limits(px(440.), px(84.)), (px(147.), px(259.)));
        assert_eq!(editor_limits(px(220.), px(84.)), (px(147.), px(147.)));
        assert_eq!(editor_limits(px(109.), px(84.)), (px(100.), px(100.)));
        assert_eq!(editor_limits(px(1.), px(84.)), (px(0.), px(0.)));
    }
}
