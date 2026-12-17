//! Navigation and actions for the remote directory picker.
use super::*;
use crate::a11y_controls::{Control, press_on};
use crate::i18n::{t, tf};
use crate::ui;

#[derive(Default)]
pub(super) struct Browser {
    pub(super) dir: String,
    pins: Vec<String>,
    hidden: bool,
    many: bool,
    naming: bool,
    creating: bool,
    ready: bool,
}

fn crumbs(dir: &str) -> Vec<(String, String)> {
    let (root, rest) = if ui::windows_path(dir) && dir.as_bytes().get(2) == Some(&b'/') { dir.split_at(3) } else { ("/", dir) };
    let mut path = root.to_string();
    let mut parts = vec![(root.into(), path.clone())];
    for name in rest.split('/').filter(|s| !s.is_empty()) {
        path.push_str(name);
        path.push('/');
        parts.push((name.to_string(), path.clone()));
    }
    parts
}

#[test]
fn breadcrumbs_preserve_the_host_root() {
    assert_eq!(crumbs("C:/work/one/")[1].1, "C:/work/");
    assert_eq!(crumbs("/srv/one/")[1].1, "/srv/");
}

impl Picker {
    pub(crate) fn with_browser(mut self, pins: Vec<String>, many: bool) -> Self {
        self.browser = Some(Box::new(Browser { pins, many, ..Default::default() }));
        self
    }

    pub(crate) fn listing(&mut self, dir: String, cx: &mut Context<Self>) -> bool {
        let Some(b) = &mut self.browser else { return false };
        b.dir = dir;
        b.ready = false;
        let hidden = b.hidden;
        if let Some(checked) = &mut self.checked {
            checked.clear();
        }
        self.set_dirs(Vec::new(), t("Loading…"), false, cx);
        hidden
    }

    pub(crate) fn listed(&mut self, readable: bool) {
        if let Some(b) = &mut self.browser {
            b.ready = readable;
        }
    }

    pub(crate) fn update_pins(&mut self, pins: Vec<String>, cx: &mut Context<Self>) {
        if let Some(b) = &mut self.browser {
            b.pins = pins;
            cx.notify();
        }
    }

    fn browse(&mut self, dir: String, cx: &mut Context<Self>) {
        if let Some(b) = &mut self.browser {
            if b.creating {
                return;
            }
            if b.naming {
                b.naming = false;
                self.sources = vec![Source::Dirs { items: Vec::new(), status: t("Loading…").into() }];
                self.placeholder = t("Path of the folder (~ is your home folder)").into();
            }
        }
        self.checked = None;
        self.set_query(dir, cx);
    }

    fn name_folder(&mut self, cx: &mut Context<Self>) {
        let Some(b) = &mut self.browser else { return };
        if !b.ready || b.naming {
            return;
        }
        b.naming = true;
        self.checked = None;
        self.sources = vec![Source::Input { verb: t("Create folder"), kind: InputKind::Name }];
        self.placeholder = t("Type a name").into();
        self.set_query(String::new(), cx);
    }

    pub(crate) fn naming_folder(&self) -> bool {
        self.browser.as_ref().is_some_and(|b| b.naming)
    }

    pub(crate) fn start_create(&mut self, cx: &mut Context<Self>) -> Option<String> {
        let b = self.browser.as_mut()?;
        let name = self.query.trim();
        if !b.naming || b.creating || name.is_empty() || matches!(name, "." | "..") || name.contains(['/', '\0', '\n', '\r']) {
            return None;
        }
        b.creating = true;
        cx.notify();
        Some(format!("{}{name}", b.dir))
    }

    pub(crate) fn finish_create(&mut self, result: Result<String, String>, cx: &mut Context<Self>) {
        let Some(b) = &mut self.browser else { return };
        b.creating = false;
        match result {
            Ok(path) => self.browse(format!("{path}/"), cx),
            Err(error) => self.set_query_message(&error, cx),
        }
    }

    pub(crate) fn cancel_name(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(b) = self.browser.as_ref().filter(|b| b.naming && !b.creating) else { return false };
        self.browse(b.dir.clone(), cx);
        true
    }

    pub(super) fn directory_bar(&self, p: &theme::Palette, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let b = self.browser.as_ref()?;
        let mut parts = crumbs(&b.dir);
        let parent = parts.get(parts.len().saturating_sub(2)).map(|(_, path)| path.clone()).unwrap_or_default();
        let mut bar = div().w_full().min_w_0().flex().items_center().gap(px(3.));
        if !b.naming {
            bar = bar.child(tool("dir-up", "arrow-up", t("Parent folder"), false, p, cx, move |this, cx| this.browse(parent.clone(), cx)));
        }
        let mut trail = div().flex_1().min_w_0().flex().items_center().overflow_hidden();
        if parts.len() > 4 {
            parts.drain(1..parts.len() - 3);
        }
        for (i, (name, path)) in parts.into_iter().enumerate() {
            if i > 0 {
                trail = trail.child(ui::icon("chevron-right", 11., p.text_muted));
            }
            let key = format!("dir-crumb-{i}");
            let el = div()
                .id(gpui::ElementId::Name(key.clone().into()))
                .min_w_0()
                .px(px(4.))
                .py(px(5.))
                .rounded(px(4.))
                .cursor_pointer()
                .hover(|d| d.bg(c(p.surface_hover)))
                .child(div().truncate().child(name));
            let action = Control::button(t("Open Folder"), key, path.clone(), |_, _| {});
            trail = trail.child(press_on(el, action, cx, move |this, _, cx| this.browse(path.clone(), cx)));
        }
        bar = bar.child(trail);
        if b.naming {
            bar = bar.child(tool("dir-cancel", "x", t("Cancel"), false, p, cx, |this, cx| {
                this.cancel_name(cx);
            }));
        } else {
            if b.ready {
                let path = if b.dir == "/" { b.dir.clone() } else { b.dir.trim_end_matches('/').to_string() };
                let pinned = b.pins.contains(&path);
                bar = bar
                    .child(tool("dir-pin", "star", if pinned { t("Remove from Favorites") } else { t("Add to Favorites") }, pinned, p, cx, move |_, cx| {
                        cx.emit(PickerEvent::PinDirectory(path.clone(), !pinned))
                    }))
                    .child(tool("dir-create", "folder-plus", t("New Folder…"), false, p, cx, Self::name_folder));
                if b.many {
                    bar = bar.child(tool("dir-many", "list", t("Select multiple folders"), self.checked.is_some(), p, cx, |this, cx| {
                        this.checked = this.checked.is_none().then(BTreeSet::new);
                        this.refilter();
                        cx.notify();
                    }));
                }
            }
            bar = bar.child(tool(
                "dir-hidden",
                "eye",
                if b.hidden { t("Hide hidden folders") } else { t("Show hidden folders") },
                b.hidden,
                p,
                cx,
                |this, cx| {
                    if let Some(b) = &mut this.browser {
                        b.hidden = !b.hidden;
                    }
                    this.query_changed(cx);
                },
            ));
        }
        let mut panel = div().flex().flex_col().gap(px(4.)).child(bar);
        if !b.pins.is_empty() && !b.naming {
            let mut pins = div().id("dir-pins").flex().items_center().gap(px(4.)).overflow_x_scroll().child(ui::icon("star", 12., p.accent));
            for (i, path) in b.pins.iter().enumerate() {
                let dest = format!("{}/", path.trim_end_matches('/'));
                let key = format!("dir-favorite-{i}");
                let name = if path == "/" { "/" } else { ui::file_name(path) };
                let label = tf("Open “{}”", &[path]);
                let el = div()
                    .id(gpui::ElementId::Name(key.clone().into()))
                    .debug_selector(move || format!("dir-favorite-{i}"))
                    .flex_none()
                    .max_w(px(160.))
                    .px(px(7.))
                    .py(px(3.))
                    .rounded(px(5.))
                    .bg(c(p.surface))
                    .cursor_pointer()
                    .hover(|d| d.bg(c(p.surface_hover)))
                    .child(div().truncate().child(name.to_owned()));
                pins = pins.child(press_on(el, Control::button(t("Open Folder"), key, label, |_, _| {}), cx, move |this, _, cx| this.browse(dest.clone(), cx)));
            }
            panel = panel.child(pins);
        }
        Some(panel.into_any_element())
    }
}

fn tool(
    id: &'static str,
    glyph: &'static str,
    label: &'static str,
    active: bool,
    p: &theme::Palette,
    cx: &Context<Picker>,
    run: impl Fn(&mut Picker, &mut Context<Picker>) + 'static,
) -> gpui::Stateful<gpui::Div> {
    let el = ui::icon_button(id, glyph, label, p).debug_selector(move || id.into()).when(active, |d| d.bg(c(p.surface_active)));
    press_on(el, Control::button(t("Open Folder"), id, label, |_, _| {}), cx, move |this, _, cx| run(this, cx))
}
