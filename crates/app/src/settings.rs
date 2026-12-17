//! Dataflect settings. Kept as a GPUI global; fields grow with the settings page.

use gpui::Global;

#[derive(Clone, Debug)]
pub struct Settings {
    /// The database workspace is the app; kept so the moved code's checks stay meaningful.
    pub database_enabled: bool,
    pub theme: String,
    pub editor_font_family: Option<String>,
    pub editor_font_size: f32,
    pub editor_line_height: f32,
    pub icon_theme: String,
    pub ui_font: Option<String>,
    pub reduce_motion: Option<bool>,
}

impl Global for Settings {}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            database_enabled: true,
            theme: "auto".into(),
            editor_font_family: None,
            editor_font_size: theme::text::CODE.0,
            editor_line_height: theme::text::CODE.1,
            icon_theme: crate::icon_theme::ALL[0].id().into(),
            ui_font: None,
            reduce_motion: None,
        }
    }
}

/// Where Dataflect keeps its configuration (`DATAFLECT_CONFIG_DIR` overrides it).
pub fn config_dir() -> Option<std::path::PathBuf> {
    if let Some(dir) = std::env::var_os("DATAFLECT_CONFIG_DIR") {
        return Some(dir.into());
    }
    dirs::config_dir().map(|d| d.join("Dataflect"))
}
