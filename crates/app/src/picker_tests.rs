use super::*;

fn setup<'a>(cx: &'a mut gpui::TestAppContext, source: Source, query: &str) -> (gpui::Entity<Picker>, &'a mut gpui::VisualTestContext) {
    crate::qa_workbench_tests::globals(cx);
    let query = query.to_string();
    let (picker, cx) = cx.add_window_view(|_, cx| Picker::new(vec![source], "", &query, None, cx));
    picker.update_in(cx, |p, window, cx| window.focus(&p.focus_handle(cx)));
    (picker, cx)
}

fn shortcut(key: &str) -> String {
    format!("{}-{key}", if cfg!(target_os = "macos") { "cmd" } else { "ctrl" })
}

#[gpui::test]
fn picker_pinned_actions_stay_above_search_and_prefer_the_first_match(cx: &mut gpui::TestAppContext) {
    crate::qa_workbench_tests::globals(cx);
    let (picker, cx) = cx.add_window_view(|_, cx| {
        let items = ["Filter", "Export", "Alpha", "Order Total"].map(|label| PickItem { label: label.into(), detail: None, keys: None }).to_vec();
        Picker::new(vec![Source::List { prefix: "", items }], "", "", Some(Pick::Item { source: 0, index: 2 }), cx).with_pinned_items(0, 2, "No matches")
    });
    picker.update_in(cx, |picker, window, cx| {
        window.focus(&picker.focus_handle(cx));
        assert_eq!(picker.a11y_view(4, window).selected, Some(2));
    });
    cx.simulate_input("Order Total");
    picker.update_in(cx, |picker, window, cx| {
        let rows = picker.a11y_view(4, window);
        assert_eq!(rows.selected, Some(2));
        assert_eq!(picker.visible_items(0).collect::<Vec<_>>(), vec![0, 1, 3]);

        picker.set_query("Nothing here".to_owned(), cx);
        assert_eq!(picker.labels(), ["Filter", "Export", "No matches"]);
        assert_eq!(picker.a11y_view(4, window).selected, Some(2));
        assert_eq!(picker.visible_items(0).collect::<Vec<_>>(), vec![0, 1]);
    });
}

#[gpui::test]
fn picker_many_selection_keeps_original_indices_through_filtering(cx: &mut gpui::TestAppContext) {
    use std::cell::RefCell;
    use std::rc::Rc;

    crate::qa_workbench_tests::globals(cx);
    let (picker, cx) = cx.add_window_view(|_, cx| {
        let items = ["Alpha", "Beta", "Order Total"].map(|label| PickItem { label: label.into(), detail: None, keys: None }).to_vec();
        Picker::new(vec![Source::List { prefix: "", items }], "", "", None, cx).with_many_selection([2, 2, 99])
    });
    picker.update_in(cx, |picker, window, cx| {
        window.focus(&picker.focus_handle(cx));
        assert_eq!(picker.a11y_view(3, window).checked, Some(vec![false, false, true]));
    });
    let results = Rc::new(RefCell::new(Vec::new()));
    let events = results.clone();
    let _subscription = cx.update(|_, cx| {
        cx.subscribe(&picker, move |_, event, _| match event {
            PickerEvent::ConfirmMany(indices) => events.borrow_mut().push(Some(indices.clone())),
            PickerEvent::Dismiss => events.borrow_mut().push(None),
            _ => {}
        })
    });

    cx.simulate_input("Order Total");
    assert_eq!(picker.read_with(cx, |picker, _| (picker.query().to_owned(), picker.labels())), ("Order Total".into(), vec!["Order Total".into()]));
    cx.simulate_keystrokes("tab enter escape");
    assert_eq!(results.borrow().as_slice(), [Some(vec![]), None]);

    picker.update(cx, |picker, cx| picker.set_query("Alpha".into(), cx));
    cx.simulate_keystrokes("tab");
    picker.update(cx, |picker, cx| picker.set_query("Order Total".into(), cx));
    cx.run_until_parked();
    let row = picker.update_in(cx, |picker, window, _| {
        let frame = picker.a11y_view(1, window).frames[0].expect("filtered row is painted");
        let scale = window.scale_factor();
        point(px((frame.x0 + frame.x1) as f32 / (2. * scale)), px((frame.y0 + frame.y1) as f32 / (2. * scale)))
    });
    cx.simulate_click(row, gpui::Modifiers::none());
    assert_eq!(results.borrow().as_slice(), [Some(vec![]), None], "a click toggles without confirming");
    picker.update_in(cx, |picker, window, cx| {
        assert_eq!(picker.a11y_view(1, window).checked, Some(vec![true]));
        picker.a11y_choose(0, true, cx);
        assert_eq!(picker.a11y_view(1, window).checked, Some(vec![false]));
        picker.a11y_choose(0, true, cx);
        picker.set_query("No result".into(), cx);
        assert!(picker.rows.is_empty());
    });
    cx.run_until_parked();
    let apply = cx.debug_bounds("picker-apply").expect("Apply stays visible even if all checked items are filtered out");
    cx.simulate_click(apply.center(), gpui::Modifiers::none());
    assert_eq!(results.borrow().as_slice(), [Some(vec![]), None, Some(vec![0, 2])]);
}

#[gpui::test]
fn picker_select_all_replaces_a_remote_folder_path(cx: &mut gpui::TestAppContext) {
    let (p, cx) = setup(cx, Source::Dirs { items: Vec::new(), status: "".into() }, "/home/user/");
    cx.simulate_keystrokes(&shortcut("a"));
    cx.simulate_input("/srv/İstanbul/🦀");
    assert_eq!(p.read_with(cx, |p, _| p.query.clone()), "/srv/İstanbul/🦀");
    cx.simulate_keystrokes(&format!("{} backspace", shortcut("a")));
    assert_eq!(p.read_with(cx, |p, _| p.query.clone()), "");
}

#[gpui::test]
fn picker_clipboard_shortcuts_replace_the_selection(cx: &mut gpui::TestAppContext) {
    let (p, cx) = setup(cx, Source::Dirs { items: Vec::new(), status: "".into() }, "/home/user/");
    cx.write_to_clipboard(gpui::ClipboardItem::new_string("/srv/project\r\n".into()));
    cx.simulate_keystrokes(&format!("{} {}", shortcut("a"), shortcut("v")));
    assert_eq!(p.read_with(cx, |p, _| p.query.clone()), "/srv/project");
    cx.simulate_keystrokes(&format!("{} {}", shortcut("a"), shortcut("c")));
    assert_eq!(cx.read_from_clipboard().and_then(|c| c.text()).as_deref(), Some("/srv/project"));
    cx.simulate_keystrokes(&shortcut("x"));
    assert_eq!(p.read_with(cx, |p, _| p.query.clone()), "");
}

#[gpui::test]
fn picker_secret_can_be_pasted_without_copying_it_out(cx: &mut gpui::TestAppContext) {
    let (p, cx) = setup(cx, Source::Secret { verb: "Send" }, "");
    cx.write_to_clipboard(gpui::ClipboardItem::new_string(" secret ".into()));
    cx.simulate_keystrokes(&shortcut("v"));
    assert_eq!(p.read_with(cx, |p, _| p.query.clone()), " secret ");
    cx.write_to_clipboard(gpui::ClipboardItem::new_string("unchanged".into()));
    cx.simulate_keystrokes(&format!("{} {} {}", shortcut("a"), shortcut("c"), shortcut("x")));
    assert_eq!(cx.read_from_clipboard().and_then(|c| c.text()).as_deref(), Some("unchanged"));
    assert_eq!(p.read_with(cx, |p, _| p.query.clone()), " secret ");
}

/// In a workspace with several folders, an extra folder's file is found by typing its folder name as a path prefix
/// (`repoB/src/lib.rs`), and that file comes first, not the first folder's file with the same relative path.
#[gpui::test]
fn an_extra_folders_file_is_found_by_folder_and_path(cx: &mut gpui::TestAppContext) {
    let (p, cx) = setup(cx, Source::paths(""), "");
    let sep = crate::workbench::ROOT_SEP;
    p.update(cx, |p, cx| p.set_paths(0, vec!["src/lib.rs".into(), format!("repoB{sep}src/lib.rs"), format!("repoB{sep}README.md")], false, cx));
    p.update(cx, |p, cx| p.set_query("repoB/src/lib.rs".into(), cx));
    let rows = p.read_with(cx, |p, _| p.rows.iter().map(|r| (r.label.to_string(), r.detail.as_ref().map(|d| d.to_string()))).collect::<Vec<_>>());
    assert_eq!(rows.first(), Some(&("lib.rs".to_string(), Some(format!("repoB{sep}src")))), "{rows:?}");
    assert!(!rows.iter().any(|(_, d)| d.as_deref() == Some("src")), "the first folder's lib.rs does not match repoB/…: {rows:?}");
}

/// The first folder's files are found by its name as a prefix too, and only them; the highlight stays on the file name.
#[gpui::test]
fn the_first_folders_file_is_found_by_folder_and_path(cx: &mut gpui::TestAppContext) {
    let (p, cx) = setup(cx, Source::paths(""), "");
    let sep = crate::workbench::ROOT_SEP;
    p.update(cx, |p, cx| {
        p.set_first_folder(Some("repoA".into()));
        p.set_paths(0, vec!["src/lib.rs".into(), format!("repoB{sep}src/lib.rs")], false, cx);
        p.set_query("repoA/src/lib.rs".into(), cx);
    });
    let rows =
        p.read_with(cx, |p, _| p.rows.iter().map(|r| (r.label.to_string(), r.detail.as_ref().map(|d| d.to_string()), r.hits.clone())).collect::<Vec<_>>());
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!((rows[0].0.as_str(), rows[0].1.as_deref()), ("lib.rs", Some("src")));
    assert_eq!(rows[0].2, vec![0, 1, 2, 3, 4, 5], "the whole file name is highlighted");
}

/// A typo in the middle of a file query can be corrected without deleting its suffix.
#[gpui::test]
fn picker_query_edits_at_the_caret_and_keeps_results_in_sync(cx: &mut gpui::TestAppContext) {
    let (p, cx) = setup(cx, Source::paths(""), "main.rs");
    p.update(cx, |p, cx| p.set_paths(0, vec!["main.rs".into(), "main.ts".into()], false, cx));
    cx.simulate_keystrokes("left left delete");
    cx.simulate_input("t");
    assert_eq!(p.read_with(cx, |p, _| p.query.clone()), "main.ts");
    assert_eq!(p.read_with(cx, |p, _| p.labels()), ["main.ts"]);
    cx.simulate_keystrokes("home right delete");
    assert_eq!(p.read_with(cx, |p, _| p.query.clone()), "min.ts");
    cx.simulate_keystrokes("end backspace");
    assert_eq!(p.read_with(cx, |p, _| p.query.clone()), "min.t");
}

#[gpui::test]
fn picker_shift_selection_replaces_copies_and_cuts_only_the_selected_part(cx: &mut gpui::TestAppContext) {
    let (p, cx) = setup(cx, Source::Dirs { items: Vec::new(), status: "".into() }, "/srv/İstanbul/🦀");
    cx.simulate_keystrokes("shift-left");
    p.update_in(cx, |p, window, cx| {
        let selection = p.selected_text_range(false, window, cx).unwrap();
        assert_eq!(selection.range, 14..16, "emoji occupies two UTF-16 units");
        assert!(selection.reversed, "Shift-Left leaves the caret before its anchor");
    });
    cx.simulate_keystrokes(&shortcut("c"));
    assert_eq!(cx.read_from_clipboard().and_then(|c| c.text()).as_deref(), Some("🦀"));
    cx.simulate_keystrokes(&shortcut("x"));
    assert_eq!(p.read_with(cx, |p, _| p.query.clone()), "/srv/İstanbul/");
    cx.simulate_keystrokes("home shift-right shift-right shift-right shift-right");
    cx.simulate_input("/opt");
    assert_eq!(p.read_with(cx, |p, _| p.query.clone()), "/opt/İstanbul/");
    cx.simulate_keystrokes("end shift-home right");
    p.read_with(cx, |p, _| {
        assert_eq!(p.cursor, p.query.len(), "Right collapses selection to its end");
        assert!(p.query_selection().is_empty());
    });
}

/// UTF-16 replacement and composition use the requested range, including selections
/// inside the query. They must not first clear an unrelated active selection.
#[gpui::test]
fn picker_ime_replaces_a_middle_range_and_reports_its_selection(cx: &mut gpui::TestAppContext) {
    let (p, cx) = setup(cx, Source::Dirs { items: Vec::new(), status: "".into() }, "a🦀z");
    p.update_in(cx, |p, window, cx| {
        p.replace_and_mark_text_in_range(Some(1..3), "İ中", Some(1..1), window, cx);
        assert_eq!(p.query(), "aİ中z");
        assert_eq!(p.marked_text_range(window, cx), Some(1..3));
        assert_eq!(p.selected_text_range(false, window, cx).unwrap().range, 2..2);
        p.replace_text_in_range(None, "🦀", window, cx);
        assert_eq!(p.query(), "a🦀z");
        assert_eq!(p.selected_text_range(false, window, cx).unwrap().range, 3..3);
        assert_eq!(p.marked_text_range(window, cx), None);
        // An OS range landing inside a surrogate pair is rounded to a valid UTF-8 boundary.
        let mut actual = None;
        assert_eq!(p.text_for_range(2..3, &mut actual, window, cx).as_deref(), Some("🦀"));
        assert_eq!(actual, Some(1..3));
        p.select_all(&PickSelectAll, window, cx);
        p.replace_text_in_range(Some(0..1), "b", window, cx);
        assert_eq!(p.query(), "b🦀z", "an explicit platform range takes precedence over the active selection");
    });
}

#[gpui::test]
fn moving_the_picker_caret_does_not_emit_query_or_preview_events(cx: &mut gpui::TestAppContext) {
    let (p, cx) = setup(cx, Source::Dirs { items: Vec::new(), status: "".into() }, "/srv/project");
    let emitted = std::rc::Rc::new(std::cell::Cell::new(0));
    let counter = emitted.clone();
    let _subscription = cx.update(|_, cx| cx.subscribe(&p, move |_, _: &PickerEvent, _| counter.set(counter.get() + 1)));
    cx.simulate_keystrokes("home right shift-end left end");
    assert_eq!(emitted.get(), 0, "navigation alone must not requery a remote host or change a preview");
    cx.simulate_input("x");
    assert!(emitted.get() > 0, "editing still updates results and live preview");
}

#[gpui::test]
fn a_partial_secret_selection_stays_masked_and_cannot_be_copied_or_cut(cx: &mut gpui::TestAppContext) {
    let (p, cx) = setup(cx, Source::Secret { verb: "Send" }, "İ🦀secret");
    cx.write_to_clipboard(gpui::ClipboardItem::new_string("untouched".into()));
    cx.simulate_keystrokes("home shift-right shift-right");
    cx.simulate_keystrokes(&format!("{} {}", shortcut("c"), shortcut("x")));
    assert_eq!(cx.read_from_clipboard().and_then(|c| c.text()).as_deref(), Some("untouched"));
    assert_eq!(p.read_with(cx, |p, _| p.query.clone()), "İ🦀secret");
    assert_eq!(p.read_with(cx, |p, _| p.shown_query()), "••••••••");
    cx.simulate_input("x");
    assert_eq!(p.read_with(cx, |p, _| p.query.clone()), "xsecret");
    assert_eq!(p.read_with(cx, |p, _| p.shown_query()), "•••••••");
}

fn recents_picker(cx: &mut gpui::TestAppContext) -> (gpui::Entity<Picker>, &mut gpui::VisualTestContext) {
    crate::qa_workbench_tests::globals(cx);
    let (picker, cx) = cx.add_window_view(|_, cx| {
        let row = |label: &str, detail: &str, tag: Option<&str>| RecentDir {
            item: PickItem { label: label.to_string().into(), detail: Some(detail.to_string().into()), keys: None },
            tag: tag.map(|t| t.to_string().into()),
        };
        Picker::new(vec![Source::Dirs { items: Vec::new(), status: "Loading…".into() }], "", "/mess-apps/", None, cx).with_dir_recents(DirRecents {
            query: "/mess-apps/".into(),
            title: "Recent on mess-d".into(),
            list_title: "In /mess-apps/".into(),
            items: vec![row("erp", "/mess-apps · 2h", None), row("billing", "/srv/apps · 3d", None), row("mess", "/ · 5m", Some("open"))],
        })
    });
    picker.update_in(cx, |p, window, cx| window.focus(&p.focus_handle(cx)));
    (picker, cx)
}

/// The folder picker of *Open Folder on <host>…*, its path untouched: the host's recent folders under a heading come first, the
/// cursor on the first of them, then a heading over the folders of the path; the arrows skip the headings, and Enter picks the
/// recent (`Pick::Recent`). The list of folders arriving later keeps the cursor where it is.
#[gpui::test]
fn untouched_folder_picker_offers_the_hosts_recents_first(cx: &mut gpui::TestAppContext) {
    let (p, cx) = recents_picker(cx);
    let labels = |cx: &mut gpui::VisualTestContext| p.read_with(cx, |p, _| p.labels());
    assert_eq!(labels(cx), ["Recent on mess-d", "erp", "billing", "mess", "In /mess-apps/", "Open “/mess-apps/”", "Loading…"]);
    assert_eq!(p.read_with(cx, |p, _| p.selected_for_test()), 1, "on the first recent");
    p.update(cx, |p, cx| p.set_dirs(vec![PickItem { label: "erp/".into(), detail: None, keys: None }], "", false, cx));
    assert_eq!(labels(cx), ["Recent on mess-d", "erp", "billing", "mess", "In /mess-apps/", "Open “/mess-apps/”", "erp/"]);
    assert_eq!(p.read_with(cx, |p, _| p.selected_for_test()), 1, "still on the first recent once the folders are listed");
    cx.simulate_keystrokes("up");
    assert_eq!(p.read_with(cx, |p, _| p.selected_for_test()), 6, "up from the first recent wraps to the last row, past the heading");
    cx.simulate_keystrokes("down down down down");
    assert_eq!(p.read_with(cx, |p, _| p.selected_for_test()), 5, "down from the last recent skips the heading over the folders");
    cx.simulate_keystrokes("up");
    assert_eq!(p.read_with(cx, |p, _| p.selected_for_test()), 3);

    let picked = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let sink = picked.clone();
    let _subscription = cx.update(|_, cx| {
        cx.subscribe(&p, move |_, event, _| match event {
            PickerEvent::Confirm(pick) | PickerEvent::Complete(pick) => sink.borrow_mut().push(*pick),
            _ => {}
        })
    });
    cx.simulate_keystrokes("tab enter");
    assert_eq!(picked.borrow().as_slice(), [Pick::Recent(2)], "Tab does nothing on a recent; Enter picks it");
}

/// Typing anything hides the recents: the list is the folders again, as before.
#[gpui::test]
fn typing_hides_the_recents(cx: &mut gpui::TestAppContext) {
    let (p, cx) = recents_picker(cx);
    cx.simulate_input("e");
    assert_eq!(p.read_with(cx, |p, _| p.labels()), ["Open “/mess-apps/e”", "Loading…"]);
    cx.simulate_keystrokes("backspace");
    assert_eq!(p.read_with(cx, |p, _| p.labels()).first().map(String::as_str), Some("Recent on mess-d"), "back at the start path they show again");
}

/// Assistive technology reads the headings as headings, not as choices.
#[gpui::test]
fn recents_headings_are_not_choices_for_assistive_technology(cx: &mut gpui::TestAppContext) {
    let (p, cx) = recents_picker(cx);
    let view = p.update_in(cx, |p, window, _| p.a11y_view(10, window));
    assert_eq!(view.headings, [0, 4]);
    assert_eq!(view.rows[3].1.as_deref(), Some("/ · 5m · open"), "the open tag is read with the detail");
}
