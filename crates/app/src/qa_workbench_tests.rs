//! Test fixtures for the Dataflect window: globals, a window with the database page, and scratch directories.

use std::path::PathBuf;

use gpui::{Entity, Focusable, TestAppContext, VisualTestContext};

use crate::ui::ActiveTheme;
use crate::workbench::Workbench;

/// Every fixture lives under one scratch directory (never the user's files).
fn qa_root() -> PathBuf {
    let base = std::env::var_os("DATAFLECT_QA_TMP").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    let d = base.join(format!("dataflect-qa-wb-{}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    crate::ui::canonical_for_test(d)
}

/// A new empty directory named `name`. Tests run in parallel, so two calls with the same `name` must not share a
/// directory: it lives under a counter folder of its own, and keeps `name` as its last component.
pub(crate) fn fresh(name: &str) -> PathBuf {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let d = qa_root().join(NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed).to_string()).join(name);
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    crate::ui::canonical_for_test(&d)
}

pub(crate) fn globals(cx: &mut TestAppContext) {
    cx.update(|cx| {
        crate::bind_keys(cx);
        cx.set_global(ActiveTheme(theme::DARK));
        cx.set_global(crate::settings::Settings::default());
    });
}

pub(crate) fn setup(cx: &mut TestAppContext) -> (Entity<Workbench>, &mut VisualTestContext) {
    globals(cx);
    let (wb, cx) = cx.add_window_view(Workbench::new);
    wb.update_in(cx, |wb, window, cx| window.focus(&wb.focus_handle(cx)));
    (wb, cx)
}
