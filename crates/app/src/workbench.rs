//! Dataflect main window: hosts the database workspace, which is the whole app.

pub(crate) use gpui::{
    AnyElement, App, Context, Entity, FocusHandle, Focusable, MouseButton, SharedString, Subscription, Window, actions, div, prelude::*, px,
};
pub(crate) use crate::picker::PickItem;

pub(crate) use crate::settings::Settings;
pub(crate) use crate::ui::{self, ActiveTheme, Palette, c, icon, layout, palette, text};

#[path = "workbench_database.rs"]
pub(crate) mod database_glue;
#[cfg_attr(not(any(target_os = "macos", windows)), allow(dead_code))]
#[path = "a11y.rs"]
pub mod a11y;
pub(crate) use database_glue::{
    BACKGROUND_BACKUPS_ARG, CHECK_DATABASE_AUDIT_ENROLLMENT_ARG, CHECK_DATABASE_CLIENT_CONNECTION_ARG, CHECK_DATABASE_DRIVER_ARG,
    CHECK_DATABASE_WRITE_POLICY_ARG, SEND_DATABASE_AUDIT_HEARTBEAT_ARG, check_database_audit_enrollment, check_database_driver_cli,
    check_database_write_policy_cli, keys as database_keys, run_database_backups_cli, run_database_client_check, send_database_audit_heartbeat,
    start_database_audit_heartbeat, start_database_recovery_jobs, start_database_ssh_masters,
};

actions!(
    dataflect,
    [Quit, OpenDatabaseManager, OpenDatabaseObject, DatabaseFocusNext, DatabaseFocusPrevious, ActivateDatabaseToolbarControl]
);

#[cfg(test)]
actions!(dataflect, [ShowExplorer]);

/// Codeyard's side views. Dataflect has none: the database page owns the whole window. Kept for the moved tests, which
/// close the side bar before they measure the page.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Panel {
    Explorer,
    Search,
}

#[cfg(test)]
#[derive(Default)]
pub(crate) struct Chrome {
    pub(crate) panel: Option<Panel>,
    pub(crate) sidebar_w: f32,
}

/// Where Dataflect keeps its local state (profiles, history, jobs). `DATAFLECT_STATE_DIR` overrides it for tests.
pub(crate) fn state_path() -> Option<std::path::PathBuf> {
    if let Some(dir) = std::env::var_os("DATAFLECT_STATE_DIR") {
        return Some(std::path::PathBuf::from(dir).join("state.db"));
    }
    dirs::state_dir().or_else(dirs::data_local_dir).map(|d| d.join("Dataflect").join("state.db"))
}

/// Separator between a folder and a path in pickers.
pub(crate) const ROOT_SEP: &str = " › ";

/// Where a notice comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoticeSource {
    App,
}

/// A short message shown at the bottom of the window until dismissed or replaced.
#[derive(Clone, Debug)]
pub enum Notice {
    Info(SharedString),
    Error(SharedString),
}

const SYMBOL_DARK: &[u8] = include_bytes!("../assets/brand/symbol-dark.png");
const SYMBOL_LIGHT: &[u8] = include_bytes!("../assets/brand/symbol-light.png");

/// Room for the macOS traffic lights; the system draws them at a fixed size in screen points.
const TRAFFIC_LIGHT_ROOM: f32 = 78.;

/// What fills the window. Dataflect has one page; the enum keeps the shape the database code and its tests use.
#[derive(Clone)]
pub(crate) enum Page {
    Database(Entity<database_glue::DatabasePage>),
}

pub(crate) struct Tabs {
    pub(crate) page: Option<Page>,
    /// The page is in front (always, in Dataflect).
    pub(crate) page_active: bool,
    pub(crate) open_error: Option<(SharedString, SharedString)>,
}

pub struct Workbench {
    pub(crate) tabs: Tabs,
    #[cfg(test)]
    pub(crate) chrome: Chrome,
    notice: Option<Notice>,
    dark: bool,
    symbol_dark: std::sync::Arc<gpui::Image>,
    symbol_light: std::sync::Arc<gpui::Image>,
    _appearance: Subscription,
}

/// Follows the system unless `DATAFLECT_APPEARANCE` is `light` or `dark`.
fn is_dark(appearance: gpui::WindowAppearance) -> bool {
    match std::env::var("DATAFLECT_APPEARANCE").as_deref() {
        Ok("light") => false,
        Ok("dark") => true,
        _ => matches!(appearance, gpui::WindowAppearance::Dark | gpui::WindowAppearance::VibrantDark),
    }
}

impl Workbench {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let page = Self::new_database_page(window, cx);
        let dark = is_dark(window.appearance());
        cx.set_global(ActiveTheme(if dark { theme::DARK } else { theme::LIGHT }));
        let appearance = cx.observe_window_appearance(window, |this, window, cx| {
            this.dark = is_dark(window.appearance());
            cx.set_global(ActiveTheme(if this.dark { theme::DARK } else { theme::LIGHT }));
            cx.notify();
        });
        Self {
            tabs: Tabs { page: Some(Page::Database(page)), page_active: true, open_error: None },
            #[cfg(test)]
            chrome: Chrome::default(),
            notice: None,
            dark,
            symbol_dark: std::sync::Arc::new(gpui::Image::from_bytes(gpui::ImageFormat::Png, SYMBOL_DARK.to_vec())),
            symbol_light: std::sync::Arc::new(gpui::Image::from_bytes(gpui::ImageFormat::Png, SYMBOL_LIGHT.to_vec())),
            _appearance: appearance,
        }
    }

    fn title_bar(&self, window: &Window, p: &Palette) -> impl IntoElement {
        let symbol = if self.dark { self.symbol_dark.clone() } else { self.symbol_light.clone() };
        let mac = cfg!(target_os = "macos");
        div()
            .id("title-bar")
            .debug_selector(|| "title-bar".into())
            .h(px(layout::TITLEBAR_H))
            .flex_none()
            .flex()
            .items_center()
            .bg(c(p.surface))
            .border_b_1()
            .border_color(c(p.border))
            .on_click(|ev, window, _| {
                if ev.click_count() == 2 {
                    window.titlebar_double_click();
                }
            })
            .when(mac, |d| d.child(div().w(px(TRAFFIC_LIGHT_ROOM)).flex_none()))
            .child(
                div()
                    .id("window-drag-region")
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .px(px(theme::SPACE[4]))
                    .flex()
                    .items_center()
                    .gap(px(theme::SPACE[3]))
                    .when(!mac, |d| d.window_control_area(gpui::WindowControlArea::Drag))
                    .child(gpui::img(symbol).h(px(14.)).w(px(21.)).flex_none())
                    .child(
                        div()
                            .text_size(px(text::SM.0))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(c(if window.is_window_active() { p.text } else { p.text_muted }))
                            .child("Dataflect"), // i18n-keep: application name.
                    ),
            )
            .when(!mac, |d| {
                let control = |id: &'static str, glyph: &'static str, area: gpui::WindowControlArea| {
                    let p = *p;
                    div()
                        .id(id)
                        .w(px(46.))
                        .h_full()
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_center()
                        .window_control_area(area)
                        .hover(move |s| s.bg(c(if id == "window-close" { ui::tinted_bg(p.surface, p.danger, 0.28, p.text) } else { p.surface_hover })))
                        .child(icon(glyph, 14., p.text))
                };
                d.child(control("window-minimize", "minus", gpui::WindowControlArea::Min))
                    .child(control("window-maximize", if window.is_maximized() { "copy" } else { "square" }, gpui::WindowControlArea::Max))
                    .child(control("window-close", "x", gpui::WindowControlArea::Close))
            })
    }

    pub(crate) fn notify(&mut self, _source: NoticeSource, notice: Notice) {
        self.notice = Some(notice);
    }

    #[cfg(test)]
    pub(crate) fn notice_text(&self) -> Option<String> {
        self.notice.as_ref().map(|n| match n {
            Notice::Info(text) | Notice::Error(text) => text.to_string(),
        })
    }

    /// No side views in Dataflect.
    #[cfg(test)]
    pub(crate) fn view_shown(&self, _panel: Panel) -> bool {
        false
    }

    pub(crate) fn page(&self) -> &Entity<database_glue::DatabasePage> {
        match &self.tabs.page {
            Some(Page::Database(page)) => page,
            None => unreachable!("Dataflect always shows the database page"),
        }
    }

    pub fn focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.page().focus_handle(cx));
    }

    /// The database workspace is always open; the action brings it to the keyboard.
    pub(super) fn open_database_manager(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.tabs.page_active = true;
        self.focus(window, cx);
        cx.notify();
    }
}

impl Focusable for Workbench {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.page().focus_handle(cx)
    }
}

impl Render for Workbench {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *palette(cx);
        // The window draws again: the painted controls it lists for assistive technology are recorded anew.
        let me = window.window_handle().window_id();
        crate::a11y_controls::Controls::clear(cx, me);
        let open: Vec<gpui::WindowId> = cx.windows().iter().map(|w| w.window_id()).collect();
        crate::a11y_controls::Controls::retain(cx, &open);
        div()
            .id("dataflect")
            .size_full()
            .flex()
            .flex_col()
            .font_family(ui::UI_FONT)
            .bg(c(p.bg))
            .text_color(c(p.text))
            .child(self.title_bar(window, &p))
            .on_action(cx.listener(|this, _: &OpenDatabaseManager, window, cx| this.open_database_manager(window, cx)))
            .child(div().flex_1().min_h_0().flex().flex_col().child(self.page().clone()))
            .when_some(self.notice.clone(), |d, notice| {
                let (text, color) = match notice {
                    Notice::Info(text) => (text, p.text),
                    Notice::Error(text) => (text, p.danger),
                };
                d.child(
                    div()
                        .id("dataflect-notice")
                        .flex()
                        .items_center()
                        .justify_between()
                        .px(px(theme::SPACE[6]))
                        .py(px(theme::SPACE[3]))
                        .border_t_1()
                        .border_color(c(p.border))
                        .bg(c(p.surface_raised))
                        .text_size(px(text::SM.0))
                        .text_color(c(color))
                        .child(text)
                        .child(
                            div()
                                .id("dataflect-notice-close")
                                .cursor_pointer()
                                .text_color(c(p.text_muted))
                                .child(crate::i18n::t("Dismiss"))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.notice = None;
                                    cx.notify();
                                })),
                        ),
                )
            })
    }
}

pub struct Tooltip(pub SharedString);

impl Render for Tooltip {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *palette(cx);
        let tip = self.0.clone();
        div()
            .debug_selector(move || format!("tooltip:{tip}"))
            .font_family(ui::UI_FONT)
            .text_size(px(text::XS.0))
            .px(px(theme::SPACE[4]))
            .py(px(theme::SPACE[2]))
            .bg(c(p.surface_raised))
            .border_1()
            .border_color(c(p.border))
            .rounded(px(theme::radius::MD))
            .text_color(c(p.text))
            .child(self.0.clone())
    }
}

#[allow(unused)]
fn _keep(_: AnyElement) {}
