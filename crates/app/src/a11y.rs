//! The accessibility tree of the Dataflect window (VoiceOver on macOS, UI Automation on Windows).
//!
//! Derived from Codeyard's workbench tree, reduced to what Dataflect draws: the controls each view declares where it paints
//! them (`a11y_controls.rs`), the database page's picker, and the notice. The snapshot is plain data so tests can read it.

use super::*;
use crate::i18n::t;
use accesskit::{Action, ActionRequest, Live, Node, NodeId, Role, TreeId, TreeInfo, TreeUpdate};

const ROOT: NodeId = NodeId(1);
const NOTICE: NodeId = NodeId(8);
const PICKER: NodeId = NodeId(9);
const PICKER_INPUT: NodeId = NodeId(10);
const PICKER_LIST: NodeId = NodeId(11);
const PICKER_APPLY: NodeId = NodeId(32);
const PICK_OPTION: u64 = 0x40_0000;
const BLOCK: u64 = 0x10_0000;
/// At most this many picker rows are exposed to assistive technology.
const MAX_OPTIONS: usize = 500;

/// A list of options: picker rows.
#[derive(Clone, PartialEq, Debug, Default)]
pub struct ListSnap {
    pub rows: Vec<(String, Option<String>)>,
    pub rows_total: usize,
    pub selected: Option<usize>,
    /// Where each row was painted (physical pixels; `None` or missing: not on screen).
    pub frames: Vec<Option<accesskit::Rect>>,
    /// Where the list itself was painted.
    pub bounds: Option<accesskit::Rect>,
}

#[derive(Clone, PartialEq, Debug)]
pub struct PickerSnap {
    pub label: String,
    pub message: Option<String>,
    pub query: String,
    pub list: ListSnap,
    /// Which rows of `list` are section headings: read as labels, not choices.
    pub headings: Vec<usize>,
    pub checked: Option<Vec<bool>>,
    pub empty: Option<String>,
    pub bounds: Option<accesskit::Rect>,
    pub input: Option<accesskit::Rect>,
    pub apply: Option<accesskit::Rect>,
}

impl PickerSnap {
    fn of(picker: &crate::picker::Picker, window: &Window) -> Self {
        let v = picker.a11y_view(MAX_OPTIONS, window);
        PickerSnap {
            label: v.placeholder,
            message: v.message,
            query: v.query,
            list: ListSnap { rows: v.rows, rows_total: v.rows_total, selected: v.selected, frames: v.frames, bounds: v.list },
            headings: v.headings,
            checked: v.checked,
            empty: v.empty,
            bounds: v.bounds,
            input: v.input,
            apply: v.apply,
        }
    }
}

#[derive(Clone, PartialEq, Debug)]
pub struct NoticeSnap {
    pub text: String,
    pub error: bool,
}

#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub enum FocusSnap {
    #[default]
    Window,
    Picker,
}

/// What the window holds, as plain data.
#[derive(Clone, PartialEq, Debug, Default)]
pub struct Snapshot {
    pub title: String,
    /// Controls the views declared where they are drawn (`a11y_controls.rs`), in this window's last frame.
    pub(crate) controls: Vec<crate::a11y_controls::ControlSnap>,
    pub picker: Option<PickerSnap>,
    pub notice: Option<NoticeSnap>,
    pub focus: FocusSnap,
}

fn list_nodes(list: &ListSnap, label: &str, base: u64, checked: Option<&[bool]>, headings: &[usize], nodes: &mut Vec<(NodeId, Node)>) -> Node {
    let mut node = Node::new(Role::ListBox);
    node.set_label(label.to_string());
    if checked.is_some() {
        node.set_multiselectable();
    }
    let mut ids = Vec::new();
    let options = list.rows_total.saturating_sub(headings.len());
    let mut position = 0;
    for (i, (name, detail)) in list.rows.iter().enumerate() {
        let oid = NodeId(base + i as u64);
        if headings.contains(&i) {
            let mut heading = Node::new(Role::Label);
            heading.set_label(name.clone());
            if let Some(b) = list.frames.get(i).copied().flatten() {
                heading.set_bounds(b);
            }
            ids.push(oid);
            nodes.push((oid, heading));
            continue;
        }
        position += 1;
        let mut o = Node::new(Role::ListBoxOption);
        o.set_label(name.clone());
        if let Some(d) = detail.as_ref().filter(|d| !d.is_empty()) {
            o.set_description(d.clone());
        }
        o.set_selected(checked.map_or(list.selected == Some(i), |checked| checked.get(i).copied().unwrap_or(false)));
        if let Some(b) = list.frames.get(i).copied().flatten() {
            o.set_bounds(b);
        }
        o.set_position_in_set(position);
        o.set_size_of_set(options);
        o.add_action(Action::Click);
        o.add_action(Action::Focus);
        ids.push(oid);
        nodes.push((oid, o));
    }
    node.set_children(ids);
    if let Some(b) = list.bounds {
        node.set_bounds(b);
    }
    node
}

fn selected_option(list: &ListSnap, base: u64) -> Option<NodeId> {
    list.selected.filter(|i| *i < list.rows.len()).map(|i| NodeId(base + i as u64))
}

impl Snapshot {
    pub fn to_tree(&self) -> TreeUpdate {
        let mut nodes: Vec<(NodeId, Node)> = Vec::new();
        let mut root = Node::new(Role::Window);
        root.set_label(self.title.clone());
        let mut kids = Vec::new();
        for (surface, ids) in crate::a11y_controls::append_nodes(&self.controls, &mut nodes) {
            kids.push(crate::a11y_controls::group(surface, ids, &mut nodes));
        }

        // Notice: a live region, so a screen reader speaks it when it appears or changes.
        if let Some(n) = &self.notice {
            let mut alert = Node::new(if n.error { Role::Alert } else { Role::Status });
            alert.set_label(n.text.clone());
            alert.set_live(if n.error { Live::Assertive } else { Live::Polite });
            nodes.push((NOTICE, alert));
            kids.push(NOTICE);
        }

        // Picker: a dialog with an editable combo box and its list.
        if let Some(pk) = &self.picker {
            let mut dialog = Node::new(Role::Dialog);
            dialog.set_label(pk.label.clone());
            if let Some(m) = &pk.message {
                dialog.set_description(m.clone());
            }
            dialog.set_modal();
            if let Some(b) = pk.bounds {
                dialog.set_bounds(b);
            }
            let mut input = Node::new(Role::EditableComboBox);
            if let Some(b) = pk.input {
                input.set_bounds(b);
            }
            input.set_label(pk.label.clone());
            input.set_value(pk.query.clone());
            input.set_expanded(true);
            input.set_controls(vec![PICKER_LIST]);
            input.add_action(Action::Focus);
            if let Some(o) = selected_option(&pk.list, PICK_OPTION) {
                input.set_active_descendant(o);
            }
            let mut list = list_nodes(&pk.list, &pk.label, PICK_OPTION, pk.checked.as_deref(), &pk.headings, &mut nodes);
            if let Some(empty) = &pk.empty {
                list.set_description(empty.clone());
            }
            nodes.push((PICKER_INPUT, input));
            nodes.push((PICKER_LIST, list));
            let mut children = vec![PICKER_INPUT, PICKER_LIST];
            if pk.checked.is_some() {
                let mut apply = Node::new(Role::Button);
                apply.set_label(t("Apply"));
                apply.add_action(Action::Click);
                if let Some(bounds) = pk.apply {
                    apply.set_bounds(bounds);
                }
                children.push(PICKER_APPLY);
                nodes.push((PICKER_APPLY, apply));
            }
            dialog.set_children(children);
            nodes.push((PICKER, dialog));
            kids.push(PICKER);
        }

        root.set_children(kids);
        nodes.push((ROOT, root));
        let focus = match self.focus {
            _ if crate::a11y_controls::focus_node(&self.controls).is_some() => crate::a11y_controls::focus_node(&self.controls).expect("focused control"),
            FocusSnap::Picker if self.picker.is_some() => PICKER_INPUT,
            _ => ROOT,
        };
        TreeUpdate { nodes, tree: Some(TreeInfo::new(ROOT)), tree_id: TreeId::ROOT, focus }
    }
}

impl Workbench {
    fn a11y_picker(&self, cx: &App) -> Option<Entity<crate::picker::Picker>> {
        if cx.global::<Settings>().database_enabled
            && let Some(Page::Database(page)) = &self.tabs.page
        {
            return page.read(cx).a11y_picker().cloned();
        }
        None
    }

    /// Flat summary of the window (the tree is only built while assistive technology is active).
    pub(crate) fn a11y_snapshot(&self, window: &Window, cx: &App) -> Snapshot {
        let picker_entity = self.a11y_picker(cx);
        let picker = picker_entity.as_ref().map(|p| PickerSnap::of(p.read(cx), window));
        let focus = if picker_entity.as_ref().is_some_and(|p| p.focus_handle(cx).is_focused(window)) { FocusSnap::Picker } else { FocusSnap::Window };
        let notice = self.notice.as_ref().map(|n| match n {
            Notice::Info(text) => NoticeSnap { text: text.to_string(), error: false },
            Notice::Error(text) => NoticeSnap { text: text.to_string(), error: true },
        });
        Snapshot { title: "Dataflect".into(), controls: crate::a11y_controls::snapshot(window, cx), picker, notice, focus }
    }

    /// Action from assistive technology (main thread, in the GPUI context).
    fn a11y_action(&mut self, req: &ActionRequest, last: &Snapshot, window: &mut Window, cx: &mut Context<Self>) {
        match crate::a11y_controls::fold_as_click(req, || last.to_tree()) {
            Some(Some(click)) => return self.a11y_action(&click, last, window, cx),
            None => return,
            Some(None) => {}
        }
        if self.a11y_control_action(req, &last.controls, window, cx) {
            return;
        }
        match (req.action, req.target_node) {
            (Action::Focus, PICKER_INPUT) => {
                if let Some(picker) = self.a11y_picker(cx) {
                    window.focus(&picker.focus_handle(cx));
                }
            }
            (Action::Click, PICKER_APPLY) if last.picker.as_ref().is_some_and(|picker| picker.checked.is_some()) => {
                if let Some(picker) = self.a11y_picker(cx) {
                    picker.update(cx, |picker, cx| picker.a11y_apply(cx));
                }
            }
            (Action::Focus | Action::Click, id) if id.0 >= PICK_OPTION && id.0 < PICK_OPTION + BLOCK => {
                let index = (id.0 - PICK_OPTION) as usize;
                let Some(picker) = self.a11y_picker(cx) else { return };
                // The tree may be a quarter of a second old. Keep the action scoped to the same menu, query and row.
                let Some(previous) = &last.picker else { return };
                let Some(row) = previous.list.rows.get(index) else { return };
                let current = picker.read(cx).a11y_view(index + 1, window);
                if current.placeholder != previous.label || current.query != previous.query || current.rows.get(index) != Some(row) {
                    return;
                }
                window.focus(&picker.focus_handle(cx));
                picker.update(cx, |p, cx| p.a11y_choose(index, req.action == Action::Click, cx));
            }
            _ => {}
        }
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn a11y_action_for_test(&mut self, req: &ActionRequest, last: &Snapshot, window: &mut Window, cx: &mut Context<Self>) {
        self.a11y_action(req, last, window, cx);
    }
}

#[cfg(any(target_os = "macos", windows))]
pub use platform::attach;

/// The AccessKit adapter: `accesskit_macos` (NSAccessibility, VoiceOver) or `accesskit_windows` (UI Automation: NVDA,
/// JAWS, Narrator). Both subclass the native view or window; the tree and the actions are the same.
#[cfg(any(target_os = "macos", windows))]
mod platform {
    use super::*;
    use accesskit::{ActionHandler, ActivationHandler};
    #[cfg(target_os = "macos")]
    use accesskit_macos::SubclassingAdapter;
    #[cfg(windows)]
    use accesskit_windows::SubclassingAdapter;
    use futures::StreamExt as _;
    use futures::channel::mpsc::{UnboundedSender, unbounded};
    use gpui::{AsyncApp, WindowHandle};
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    struct Ctl {
        adapter: Option<SubclassingAdapter>,
        last: Snapshot,
        #[cfg(target_os = "macos")]
        focused: bool,
    }

    struct Activate {
        cx: AsyncApp,
        handle: WindowHandle<Workbench>,
        ctl: Rc<RefCell<Ctl>>,
        started: Rc<AtomicBool>,
    }

    impl ActivationHandler for Activate {
        fn request_initial_tree(&mut self) -> Option<TreeUpdate> {
            // The assistive technology asked for the first time: start the loop once. The tree can't be built here (no
            // GPUI context); the first TreeUpdate goes out on the next turn.
            if !self.started.swap(true, Ordering::SeqCst) {
                let (cx, handle, ctl) = (self.cx.clone(), self.handle, self.ctl.clone());
                self.cx.spawn(async move |_| pump(cx, handle, ctl).await).detach();
            }
            None
        }
    }

    /// Actions may arrive on another thread (UI Automation): they are sent to a task on the main thread.
    struct Actions(UnboundedSender<ActionRequest>);

    impl ActionHandler for Actions {
        fn do_action(&mut self, request: ActionRequest) {
            self.0.unbounded_send(request).ok();
        }
    }

    /// While active: take a snapshot, send it if changed, report window focus.
    async fn pump(mut cx: AsyncApp, handle: WindowHandle<Workbench>, ctl: Rc<RefCell<Ctl>>) {
        let mut first = true;
        loop {
            let got = handle.update(&mut cx, |wb, window, cx| (wb.a11y_snapshot(window, cx), window.is_window_active()));
            let Ok((snap, active)) = got else { return };
            let events: Vec<_> = {
                let mut c = ctl.borrow_mut();
                let changed = first || snap != c.last;
                if changed {
                    c.last = snap.clone();
                }
                #[cfg(target_os = "macos")]
                let focus_changed = first || c.focused != active;
                #[cfg(target_os = "macos")]
                {
                    c.focused = active;
                }
                #[cfg(windows)]
                let _ = active;
                let mut events = Vec::new();
                if let Some(ad) = c.adapter.as_mut() {
                    if changed {
                        events.extend(ad.update_if_active(|| snap.to_tree()));
                    }
                    #[cfg(target_os = "macos")]
                    if focus_changed {
                        events.extend(ad.update_view_focus_state(active));
                    }
                }
                events
            };
            for ev in events {
                ev.raise();
            }
            first = false;
            cx.background_executor().timer(Duration::from_millis(250)).await;
        }
    }

    /// Attach the accessibility adapter to the window. Until an assistive technology queries, the cost is a few hundred
    /// bytes and the subclass. On Windows the window must not be visible yet (open it with `show: false`).
    pub fn attach(handle: WindowHandle<Workbench>, cx: &mut App) {
        if cfg!(test) || std::env::var_os("DATAFLECT_NO_A11Y").is_some() {
            return;
        }
        let async_cx = cx.to_async();
        let ctl = Rc::new(RefCell::new(Ctl {
            adapter: None,
            last: Snapshot::default(),
            #[cfg(target_os = "macos")]
            focused: false,
        }));
        let started = Rc::new(AtomicBool::new(false));
        let raw = handle.update(cx, |_, window, _| {
            use raw_window_handle::{HasWindowHandle, RawWindowHandle};
            match HasWindowHandle::window_handle(window).ok()?.as_raw() {
                #[cfg(target_os = "macos")]
                RawWindowHandle::AppKit(h) => Some(h.ns_view.as_ptr()),
                #[cfg(windows)]
                RawWindowHandle::Win32(h) => Some(h.hwnd.get() as *mut std::ffi::c_void),
                _ => None,
            }
        });
        let Ok(Some(raw)) = raw else { return };
        #[cfg(windows)]
        {
            // `SubclassingAdapter::new` panics on a visible window; skip the adapter rather than the app.
            let visible = unsafe { windows::Win32::UI::WindowsAndMessaging::IsWindowVisible(windows::Win32::Foundation::HWND(raw)) };
            if visible.as_bool() {
                eprintln!("accessibility: the window was already visible, no UI Automation tree");
                return;
            }
        }
        let (tx, mut rx) = unbounded::<ActionRequest>();
        let activate = Activate { cx: async_cx.clone(), handle, ctl: ctl.clone(), started };
        // SAFETY: `raw` is the live NSView / HWND GPUI holds; the adapter drops with the window.
        #[cfg(target_os = "macos")]
        let adapter = unsafe { SubclassingAdapter::new(raw, activate, Actions(tx)) };
        #[cfg(windows)]
        let adapter = SubclassingAdapter::new(accesskit_windows::HWND(raw), activate, Actions(tx));
        ctl.borrow_mut().adapter = Some(adapter);
        let mut action_cx = async_cx.clone();
        async_cx
            .spawn(async move |_| {
                while let Some(request) = rx.next().await {
                    let last = ctl.borrow().last.clone();
                    if handle.update(&mut action_cx, |wb, window, cx| wb.a11y_action(&request, &last, window, cx)).is_err() {
                        return;
                    }
                }
            })
            .detach();
    }
}
