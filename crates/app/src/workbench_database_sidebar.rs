//! Shared SQLite and server sidebar. Below the dock threshold the catalog replaces
//! the document until a table is chosen, leaving the SQL editor its full height.
use super::*;
use crate::a11y_controls::Range;
use gpui::{Pixels, Point};

const DOCK_MIN: Pixels = px(560.);
const SASH: Pixels = px(7.);

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Axis {
    Width,
    Height,
}

impl Axis {
    fn position(self, point: Point<Pixels>) -> f64 {
        f64::from(if self == Self::Width { point.x } else { point.y } / px(1.))
    }
}

pub(super) struct Sidebar {
    open: bool,
    pub(super) drawer: bool,
    pub(super) sqlite_collapsed: bool,
    preferred: [Option<f64>; 2],
    focus: [FocusHandle; 2],
    drag: Option<(Axis, f64)>,
    rows: LayoutCell<usize>,
    height: Rc<LayoutCell<Pixels>>,
}

impl Sidebar {
    pub(super) fn new(cx: &Context<DatabasePage>) -> Self {
        Self {
            open: true,
            drawer: false,
            sqlite_collapsed: false,
            preferred: [None; 2],
            focus: std::array::from_fn(|_| cx.focus_handle()),
            drag: None,
            rows: LayoutCell::new(1),
            height: Rc::new(LayoutCell::new(px(500.))),
        }
    }
}

impl DatabasePage {
    fn narrow_catalog(&self) -> bool {
        self.workspace_width.get().is_some_and(|width| width < DOCK_MIN)
    }

    pub(super) fn catalog_only(&self) -> bool {
        self.narrow_catalog() && self.sidebar.drawer
    }

    pub(super) fn catalog_visible(&self) -> bool {
        if self.narrow_catalog() { self.sidebar.drawer } else { self.sidebar.open }
    }

    pub(super) fn toggle_catalog(&mut self) {
        self.sidebar.drag = None;
        if self.narrow_catalog() {
            self.sidebar.drawer = !self.sidebar.drawer;
        } else {
            self.sidebar.open = !self.sidebar.open;
            self.reveal_active_sqlite_tab();
        }
    }

    fn sidebar_range(&self, axis: Axis) -> Range {
        let width = f64::from(self.workspace_width.get().unwrap_or(px(1200.)) / px(1.));
        let (min, max, default) = match axis {
            Axis::Width => (180., (width - 350.).clamp(180., 480.), (width * 0.16).clamp(220., 300.)),
            Axis::Height => {
                (29., (f64::from(self.sidebar.height.get() / px(1.)) - 190.).clamp(29., 480.), (self.sidebar.rows.get() as f64 * 25. + 4.).clamp(29., 154.))
            }
        };
        let value = self.sidebar.preferred[axis as usize].unwrap_or(default).clamp(min, max);
        Range { value, min, max, step: 12. }
    }

    pub(super) fn catalog_width(&self) -> Pixels {
        if self.catalog_only() { self.workspace_width.get().unwrap_or_default() } else { px(self.sidebar_range(Axis::Width).value as f32) }
    }

    pub(super) fn connection_height(&self, count: usize) -> Pixels {
        self.sidebar.rows.set(count);
        px(self.sidebar_range(Axis::Height).value as f32)
    }

    fn size_sidebar(&mut self, axis: Axis, size: Option<f64>, cx: &mut Context<Self>) {
        let range = self.sidebar_range(axis);
        self.sidebar.preferred[axis as usize] = size.filter(|n| n.is_finite()).map(|n| n.clamp(range.min, range.max));
        if axis == Axis::Width {
            self.reveal_active_sqlite_tab();
        }
        cx.notify();
    }

    pub(super) fn sidebar_handle(&self, axis: Axis, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let (key, label, cursor) = match axis {
            Axis::Width => ("database-sidebar-sash", t("Resize database sidebar"), gpui::CursorStyle::ResizeLeftRight),
            Axis::Height => ("database-connections-sash", t("Resize connections list"), gpui::CursorStyle::ResizeUpDown),
        };
        let focus = self.sidebar.focus[axis as usize].clone();
        let range = self.sidebar_range(axis);
        let owner = cx.entity().downgrade();
        let semantic = Control::new(t("Database Manager"), key, accesskit::Role::Splitter, label).focus(focus.clone()).slider(range, move |size, _, cx| {
            owner.update(cx, |page, cx| page.size_sidebar(axis, Some(size), cx)).ok();
        });
        div()
            .id(key)
            .debug_selector(move || key.into())
            .relative()
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .when_else(axis == Axis::Width, |el| el.w(SASH).h_full(), |el| el.h(SASH).w_full())
            .cursor(cursor)
            .track_focus(&focus.tab_stop(true))
            .bg(c(p.surface))
            .hover(|el| el.bg(c(p.surface_hover)))
            .focus(|el| el.bg(c(p.surface_active)))
            .child(control(semantic))
            .child(div().rounded_full().bg(c(p.text_muted)).when_else(axis == Axis::Width, |el| el.w(px(2.)).h(px(24.)), |el| el.h(px(2.)).w(px(24.))))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |page, event: &gpui::MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    window.focus(&page.sidebar.focus[axis as usize]);
                    if event.click_count == 2 {
                        page.sidebar.drag = None;
                        page.size_sidebar(axis, None, cx);
                    } else {
                        page.sidebar.drag = Some((axis, axis.position(event.position) - range.value));
                        cx.notify();
                    }
                }),
            )
            .on_key_down(cx.listener(move |page, event: &gpui::KeyDownEvent, _, cx| {
                let size = match (axis, event.keystroke.key.as_str()) {
                    (_, "home") => range.min,
                    (_, "end") => range.max,
                    (Axis::Width, "left") | (Axis::Height, "up") => range.value - range.step,
                    (Axis::Width, "right") | (Axis::Height, "down") => range.value + range.step,
                    _ => return,
                };
                cx.stop_propagation();
                page.size_sidebar(axis, Some(size), cx);
            }))
    }

    pub(super) fn sidebar_size_probe(&self, cx: &Context<Self>) -> impl IntoElement {
        let height = self.sidebar.height.clone();
        let owner = cx.entity().downgrade();
        gpui::canvas(
            move |bounds, _, cx| {
                if height.replace(bounds.size.height) != bounds.size.height {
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

    pub(super) fn sidebar_drag_events(&self, cx: &Context<Self>) -> Option<impl IntoElement> {
        let (axis, offset) = self.sidebar.drag?;
        let owner = cx.entity().downgrade();
        Some(
            gpui::canvas(
                |_, _, _| (),
                move |_, (), window, _| {
                    let moving = owner.clone();
                    window.on_mouse_event(move |event: &gpui::MouseMoveEvent, phase, _, cx| {
                        if phase == gpui::DispatchPhase::Capture && event.pressed_button == Some(MouseButton::Left) {
                            moving.update(cx, |page, cx| page.size_sidebar(axis, Some(axis.position(event.position) - offset), cx)).ok();
                        }
                    });
                    window.on_mouse_event(move |event: &gpui::MouseUpEvent, phase, _, cx| {
                        if phase == gpui::DispatchPhase::Capture && event.button == MouseButton::Left {
                            owner
                                .update(cx, |page, cx| {
                                    page.sidebar.drag = None;
                                    page.size_sidebar(axis, Some(axis.position(event.position) - offset), cx);
                                })
                                .ok();
                        }
                    });
                },
            )
            .absolute(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::super::sql_check::tests::click;
    use super::*;
    use gpui::{Modifiers, VisualTestContext, point, size};

    #[gpui::test]
    fn database_sidebar_resizes_and_keeps_short_sql_windows_usable(cx: &mut gpui::TestAppContext) {
        let _language = crate::i18n::LangGuard::set("tr");
        let fixture = tempfile::tempdir().unwrap();
        let path = fixture.path().join("northwind-sales-2026-production-copy.sqlite");
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch("CREATE TABLE orders(id INTEGER PRIMARY KEY, customer_name TEXT, product_code TEXT, created_at TEXT, amount INTEGER, status TEXT);
            WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM c WHERE i<200) INSERT INTO orders SELECT i, 'Deniz', 'ABC', '2026-12-14', 12, 'paid' FROM c;
            CREATE TABLE products(id INTEGER); CREATE TABLE users(id INTEGER);").unwrap();
        let (wb, cx) = crate::qa_workbench_tests::setup(cx);
        cx.simulate_resize(size(px(1440.), px(900.)));
        wb.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
        cx.run_until_parked();
        let page = wb.read_with(cx, |wb, _| match &wb.tabs.page {
            Some(Page::Database(p)) => p.clone(),
            _ => panic!(),
        });
        page.update_in(cx, |page, window, cx| page.load(path, window, cx));
        cx.run_until_parked();
        let drag = |cx: &mut VisualTestContext, key: &'static str, delta: Point<Pixels>| {
            let start = cx.debug_bounds(key).unwrap().center();
            cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::none());
            cx.run_until_parked();
            cx.simulate_mouse_move(start + delta, Some(MouseButton::Left), Modifiers::none());
            cx.simulate_mouse_up(start + delta, MouseButton::Left, Modifiers::none());
            cx.run_until_parked();
        };
        let width = |cx: &mut VisualTestContext| cx.debug_bounds("sqlite-catalog").unwrap().size.width;
        let start = width(cx);
        drag(cx, "database-sidebar-sash", point(px(54.), px(0.)));
        assert_eq!(width(cx), start + px(54.));
        cx.simulate_keystrokes("left");
        cx.run_until_parked();
        assert_eq!(width(cx), start + px(42.));
        let top = |cx: &mut VisualTestContext| cx.debug_bounds("database-connections-sash").unwrap().top();
        let initial = top(cx);
        drag(cx, "database-connections-sash", point(px(0.), px(44.)));
        assert_eq!(top(cx), initial + px(44.));
        cx.simulate_keystrokes("up");
        cx.run_until_parked();
        assert_eq!(top(cx), initial + px(32.));
        click(cx, "database-toggle-catalog");
        click(cx, "database-toggle-catalog");
        assert_eq!(width(cx), start + px(42.));
        click(cx, "sqlite-relation-0");
        click(cx, "sqlite-new-sql");
        page.update(cx, |page, cx| page.active_sql().unwrap().update(cx, |field, cx| field.set_text_at_end("SELECT * FROM orders", cx)));
        cx.run_until_parked();
        click(cx, "sqlite-run");
        for (w, h) in [(1440., 900.), (1024., 720.), (900., 600.), (780., 640.), (660., 560.), (660., 780.)] {
            cx.simulate_resize(size(px(w), px(h)));
            cx.run_until_parked();
            let height = |cx: &mut VisualTestContext, key: &'static str| cx.debug_bounds(key).unwrap().size.height;
            let editor = height(cx, "extension-code-viewport");
            let grid = height(cx, "sqlite-grid-scroll");
            eprintln!("SQL {w}x{h} editor={editor:?} grid={grid:?}");
            assert_eq!(height(cx, "sqlite-sql-actions"), px(26.));
            assert!(editor >= px(crate::input::DATABASE_SQL_MIN_VIEW_HEIGHT));
            assert!(grid >= px(ROW_HEIGHT * 3. + 25.));
        }
        // Dataflect has no file explorer beside the page: the catalog becomes a drawer only in a narrow window.
        cx.simulate_resize(size(px(520.), px(780.)));
        cx.run_until_parked();
        click(cx, "database-toggle-catalog");
        assert!(page.read_with(cx, |p, _| p.catalog_only()));
        click(cx, "sqlite-relation-0");
        assert!(!page.read_with(cx, |p, _| p.catalog_only()));
        assert!(cx.debug_bounds("sqlite-grid-scroll").unwrap().size.height > px(ROW_HEIGHT * 3.));
    }
}
