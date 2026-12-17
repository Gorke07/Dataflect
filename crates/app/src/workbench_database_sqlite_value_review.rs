//! Compare the exact values retained by a reviewed SQLite update.
use super::*;

pub(super) const PAGE: usize = 32;

pub(super) struct Open {
    change: usize,
    page: usize,
    document: FocusHandle,
    buttons: [FocusHandle; 4],
}

pub(super) struct Pair<'a> {
    before: &'a EditValue,
    after: &'a EditValue,
    column: &'a str,
    difference: Option<usize>,
}

pub(super) fn length(value: &EditValue) -> usize {
    match value {
        EditValue::Text(text) => text.chars().count(),
        EditValue::Blob(bytes) => bytes.len(),
        _ => 1,
    }
}

fn difference<T: PartialEq>(mut a: impl Iterator<Item = T>, mut b: impl Iterator<Item = T>) -> Option<usize> {
    let mut index = 0;
    loop {
        match (a.next(), b.next()) {
            (None, None) => return None,
            (left, right) if left != right => return Some(index),
            _ => index += 1,
        }
    }
}

fn printable(ch: char) -> String {
    if ext_manifest::is_deceptive(ch) || matches!(ch, '\u{2028}' | '\u{2029}') { ch.escape_unicode().to_string() } else { ch.escape_debug().to_string() }
}

impl<'a> Pair<'a> {
    pub(super) fn from_update(draft: &'a RowEdit) -> Option<Self> {
        let RowEdit::Update { original, column, value: after } = draft else { return None };
        let before = original.get(column)?;
        let clipped = |value: &EditValue| match value {
            EditValue::Text(text) => text.chars().nth(PREVIEW_TEXT_CHARS).is_some(),
            EditValue::Blob(bytes) => bytes.len() > PREVIEW_BLOB_BYTES,
            _ => false,
        };
        if !clipped(before) && !clipped(after) {
            return None;
        }
        let difference = match (before, after) {
            (EditValue::Text(a), EditValue::Text(b)) => difference(a.chars(), b.chars()),
            (EditValue::Blob(a), EditValue::Blob(b)) => difference(a.iter(), b.iter()),
            _ => Some(0),
        };
        Some(Self { before, after, column, difference })
    }

    fn last_page(&self) -> usize {
        length(self.before).max(length(self.after)).saturating_sub(1) / PAGE
    }

    pub(super) fn summary(&self) -> String {
        let Some(pos) = self.difference else { return t("No differences.").to_owned() };
        let end = || t("End of value").to_owned();
        match (self.before, self.after) {
            (EditValue::Text(a), EditValue::Text(b)) => {
                let at = |s: &str| s.chars().nth(pos).map_or_else(end, |ch| format!("‘{}’ U+{:04X}", printable(ch), ch as u32));
                tf("First different character {} · {} → {}", &[&(pos + 1), &at(a), &at(b)])
            }
            (EditValue::Blob(a), EditValue::Blob(b)) => {
                let at = |s: &[u8]| s.get(pos).map_or_else(end, |byte| format!("0x{byte:02X}"));
                tf("First different byte {} · {} → {}", &[&(pos + 1), &at(a), &at(b)])
            }
            _ => t("The SQLite value type changed.").to_owned(),
        }
    }
}

pub(super) fn segment(value: &EditValue, page: usize) -> String {
    let start = page * PAGE;
    let total = length(value);
    if start > 0 && start >= total {
        return t("End of value").into();
    }
    let end = (start + PAGE).min(total);
    match value {
        EditValue::Text(_) if total == 0 => t("Empty text").into(),
        EditValue::Blob(_) if total == 0 => t("Empty BLOB").into(),
        EditValue::Text(text) => {
            let shown: String = text.chars().skip(start).take(PAGE).map(printable).collect();
            tf("Characters {}–{} of {} · {}", &[&(start + 1), &end, &total, &shown])
        }
        EditValue::Blob(bytes) => {
            let shown = bytes[start..end].iter().map(|byte| format!("{byte:02X}")).collect::<Vec<_>>().join(" ");
            tf("Bytes {}–{} of {} · {}", &[&(start + 1), &end, &total, &shown])
        }
        other => show_value(other),
    }
}

pub(super) fn open(page: &mut DatabasePage, target: Target, revision: u64, change: usize, window: &mut Window, cx: &mut Context<DatabasePage>) {
    let Some(editor) = page.active_sqlite_edit_mut(target).filter(|e| e.reviewed.is_some() && e.revision == revision) else { return };
    let Some(pair) = editor.drafts.get(change).and_then(Pair::from_update) else { return };
    let document = cx.focus_handle();
    window.focus(&document);
    editor.value_review = Some(Open { change, page: pair.difference.unwrap_or(0) / PAGE, document, buttons: std::array::from_fn(|_| cx.focus_handle()) });
    cx.notify();
}

#[derive(Clone, Copy)]
enum Move {
    Previous,
    Next,
    Difference,
    First,
    Last,
    Close,
}

fn navigate(page: &mut DatabasePage, target: Target, action: Move, window: &mut Window, cx: &mut Context<DatabasePage>) {
    let Some(editor) = page.active_sqlite_edit_mut(target) else { return };
    let Some(view) = editor.value_review.as_mut() else { return };
    let Some(pair) = editor.drafts.get(view.change).and_then(Pair::from_update) else { return };
    view.page = match action {
        Move::First => 0,
        Move::Last => pair.last_page(),
        Move::Previous => view.page.saturating_sub(1),
        Move::Next => (view.page + 1).min(pair.last_page()),
        Move::Difference => pair.difference.unwrap_or(0) / PAGE,
        Move::Close => {
            window.focus(&editor.value_buttons[view.change]);
            editor.value_review = None;
            cx.notify();
            return;
        }
    };
    window.focus(&view.document);
    cx.notify();
}

pub(super) fn render(target: Target, editor: &Editor, p: &Palette, cx: &mut Context<DatabasePage>) -> Option<AnyElement> {
    let view = editor.value_review.as_ref()?;
    let pair = Pair::from_update(editor.drafts.get(view.change)?)?;
    let title = tf("Full values for {}", &[&safe(pair.column, 80)]);
    let summary = pair.summary();
    let page_label = tf("Page {} of {}", &[&(view.page + 1), &(pair.last_page() + 1)]);
    let before = segment(pair.before, view.page);
    let after = segment(pair.after, view.page);
    let surface = t("Database Manager");
    let info = format!("{summary}\n{page_label}\n{}: {before}\n{}: {after}", t("Before"), t("After"));
    let mut actions = div().flex().flex_wrap().gap(px(6.));
    for (i, (id, label, action, available)) in [
        ("sqlite-values-previous", t("Previous page"), Move::Previous, view.page > 0),
        ("sqlite-values-next", t("Next page"), Move::Next, view.page < pair.last_page()),
        ("sqlite-values-difference", t("Go to first difference"), Move::Difference, pair.difference.is_some()),
        ("sqlite-values-close", t("Back to review"), Move::Close, true),
    ]
    .into_iter()
    .enumerate()
    {
        if available {
            actions = actions.child(inspector::inspector_button(id, label, &view.buttons[i], false, p, cx, move |page, window, cx| {
                navigate(page, target, action, window, cx)
            }));
        }
    }
    Some(
        div()
            .relative()
            .flex()
            .flex_col()
            .min_w_0()
            .gap(px(4.))
            .p(px(7.))
            .border_1()
            .border_color(c(p.border))
            .id("sqlite-full-values")
            .debug_selector(|| "sqlite-full-values".into())
            .track_focus(&view.document.clone().tab_stop(true))
            .focus(|panel| panel.border_color(c(p.accent)))
            .child(control(Control::text(surface, "sqlite-full-values", accesskit::Role::Document, title.clone()).value(info).focus(view.document.clone())))
            .child(title)
            .child(summary)
            .child(div().relative().child(control(Control::live_status(surface, "sqlite-values-page", page_label.clone()))).child(page_label))
            .child(detail(t("Before"), &before, p))
            .child(detail(t("After"), &after, p))
            .child(actions)
            .on_key_down(cx.listener(move |page, event: &gpui::KeyDownEvent, window, cx| {
                if event.keystroke.modifiers.modified() {
                    return;
                }
                let action = match event.keystroke.key.as_str() {
                    "left" | "pageup" => Move::Previous,
                    "right" | "pagedown" => Move::Next,
                    "home" => Move::First,
                    "end" => Move::Last,
                    "escape" => Move::Close,
                    _ => return,
                };
                navigate(page, target, action, window, cx);
                cx.stop_propagation();
            }))
            .into_any_element(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_text_differences_count_unicode_scalars_and_show_missing_suffixes() {
        let _english = crate::i18n::LangGuard::set("en");
        let before = "🌊".repeat(192);
        let update = |a: &str, b: &str| RowEdit::Update {
            original: BTreeMap::from([("message".to_owned(), EditValue::Text(a.to_owned()))]),
            column: "message".into(),
            value: EditValue::Text(b.to_owned()),
        };
        let draft = update(&before, &format!("{before}\u{202e}"));
        let pair = Pair::from_update(&draft).unwrap();
        assert_eq!(pair.difference, Some(192));
        assert!(pair.summary().contains("character 193 · End of value"));
        assert!(segment(pair.after, 6).contains("\\u{202e}"));
        assert_eq!(segment(pair.before, 6), "End of value");
        let draft = update(&format!("{before}é"), &format!("{before}ç"));
        let pair = Pair::from_update(&draft).unwrap();
        assert!(pair.summary().contains("‘é’ U+00E9 → ‘ç’ U+00E7"));
    }

    #[gpui::test]
    fn sqlite_reviews_last_blob_byte_and_full_text_before_apply(cx: &mut gpui::TestAppContext) {
        use accesskit::Role;
        let _english = crate::i18n::LangGuard::set("en");
        let fixture = tempfile::tempdir().unwrap();
        let path = fixture.path().join("changes.sqlite");
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch("CREATE TABLE items(id INTEGER PRIMARY KEY, payload BLOB, label TEXT)").unwrap();
        let mut old = vec![0x4a_u8; 129];
        old[128] = 0xfe;
        let mut new = old.clone();
        new[128] = 0xff;
        let old_text = format!("{}é", "🌊".repeat(192));
        let new_text = format!("{}ç", "🌊".repeat(192));
        db.execute("INSERT INTO items VALUES(1,?1,?2)", rusqlite::params![&old, &old_text]).unwrap();
        let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
        cx.simulate_resize(gpui::size(px(1280.), px(900.)));
        workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
        cx.run_until_parked();
        let page = workbench.read_with(cx, |wb, _| match wb.tabs.page.clone() {
            Some(Page::Database(page)) => page,
            _ => panic!("database workspace"),
        });
        page.update_in(cx, |page, window, cx| page.load(path.clone(), window, cx));
        cx.run_until_parked();
        page.update_in(cx, |page, window, cx| page.open_relation(0, window, cx));
        cx.run_until_parked();
        let click = |cx: &mut gpui::VisualTestContext, key: &'static str| {
            let bounds = cx.debug_bounds(key).unwrap_or_else(|| panic!("missing {key}"));
            cx.simulate_click(bounds.center(), gpui::Modifiers::none());
            cx.run_until_parked();
        };
        let keys = |cx: &mut gpui::VisualTestContext, keys: &str| {
            cx.simulate_keystrokes(keys);
            cx.run_until_parked();
        };
        let load = || db.query_row("SELECT payload,label FROM items", [], |row| Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, String>(1)?))).unwrap();
        let document = |cx: &mut gpui::VisualTestContext, column: &str| {
            let tree = workbench.update_in(cx, |wb, window, cx| wb.a11y_snapshot(window, cx)).to_tree();
            tree.nodes
                .iter()
                .find(|(_, node)| node.role() == Role::Document && node.label() == Some(&format!("Full values for {column}")))
                .and_then(|(_, node)| node.value())
                .expect("readable value comparison")
                .to_owned()
        };
        click(cx, "sqlite-edit-data");
        let stage = |cx: &mut gpui::VisualTestContext, cell, text: &str| {
            click(cx, cell);
            keys(cx, "f2");
            keys(cx, if cfg!(target_os = "macos") { "cmd-a" } else { "ctrl-a" });
            cx.simulate_input(text);
            keys(cx, "enter");
        };
        stage(cx, "sqlite-cell-0-1", &encode_hex(&new));
        click(cx, "sqlite-review-edit");
        click(cx, "sqlite-inspect-values-0");
        let info = document(cx, "payload");
        assert!(info.contains("First different byte 129 · 0xFE → 0xFF"), "{info}");
        assert!(info.contains("Before: Bytes 129–129 of 129 · FE"));
        assert!(info.contains("After: Bytes 129–129 of 129 · FF"));
        keys(cx, "home");
        assert!(document(cx, "payload").contains("Bytes 1–32 of 129"));
        keys(cx, "right");
        assert!(document(cx, "payload").contains("Bytes 33–64 of 129"));
        click(cx, "sqlite-values-difference");
        assert!(document(cx, "payload").contains("Page 5 of 5"));
        keys(cx, "escape");
        keys(cx, "enter");
        assert!(document(cx, "payload").contains("Page 5 of 5"), "Escape restores the inspection button");
        keys(cx, "escape");
        assert_eq!(load(), (old.clone(), old_text.clone()));
        click(cx, "sqlite-apply-edit");
        assert_eq!(load(), (new.clone(), old_text.clone()));
        stage(cx, "sqlite-cell-0-2", &new_text);
        click(cx, "sqlite-review-edit");
        click(cx, "sqlite-inspect-values-0");
        let info = document(cx, "label");
        assert!(info.contains("First different character 193 · ‘é’ U+00E9 → ‘ç’ U+00E7"), "{info}");
        keys(cx, "home");
        assert!(document(cx, "label").contains(&"🌊".repeat(32)));
        keys(cx, "end");
        assert!(document(cx, "label").contains("After: Characters 193–193 of 193 · ç"));
        keys(cx, "escape");
        assert_eq!(load(), (new, old_text));
    }
}
