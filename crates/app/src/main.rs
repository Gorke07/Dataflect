//! Dataflect: a native SQL and data manager. Window, key bindings and startup.

#![allow(dead_code)]

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

mod a11y_controls;
mod compare_logic;
mod database_sql_completion;
mod diagnostics;
mod editor;
mod file_icons_assets;
mod file_icons_drawn;
mod fsutil;
mod fuzzy;
mod i18n;
mod icon_theme;
mod input;
mod markdown;
mod painted;
mod picker;
mod question;
mod settings;
mod ssh_hosts;
mod system_prefs;
mod texttools;
mod ui;
mod workbench;

#[cfg(test)]
mod qa_workbench_tests;
#[cfg(test)]
mod test_sshd;

use gpui::{App, Application, KeyBinding, TitlebarOptions, WindowOptions, prelude::*, px, size};

use crate::editor::{IndentLine, OutdentLine, ToggleComment};
use crate::ui::{ActiveTheme, Assets};
use crate::workbench::database_keys;
use crate::workbench::{ActivateDatabaseToolbarControl, DatabaseFocusNext, DatabaseFocusPrevious, OpenDatabaseObject, Quit, Workbench};

fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("secondary-q", Quit, None),
        KeyBinding::new("left", input::FieldLeft, Some("TextField")),
        KeyBinding::new("right", input::FieldRight, Some("TextField")),
        KeyBinding::new("up", input::FieldUp, Some("TextField && code_input")),
        KeyBinding::new("down", input::FieldDown, Some("TextField && code_input")),
        KeyBinding::new("shift-left", input::FieldSelectLeft, Some("TextField && code_input")),
        KeyBinding::new("shift-right", input::FieldSelectRight, Some("TextField && code_input")),
        KeyBinding::new("shift-up", input::FieldSelectUp, Some("TextField && code_input")),
        KeyBinding::new("shift-down", input::FieldSelectDown, Some("TextField && code_input")),
        KeyBinding::new("shift-home", input::FieldSelectHome, Some("TextField && code_input")),
        KeyBinding::new("shift-end", input::FieldSelectEnd, Some("TextField && code_input")),
        KeyBinding::new("ctrl-space", input::FieldShowCompletion, Some("TextField && code_input")),
        KeyBinding::new("home", input::FieldHome, Some("TextField")),
        KeyBinding::new("end", input::FieldEnd, Some("TextField")),
        KeyBinding::new("backspace", input::FieldBackspace, Some("TextField")),
        KeyBinding::new("delete", input::FieldDelete, Some("TextField")),
        KeyBinding::new("secondary-a", input::FieldSelectAll, Some("TextField")),
        KeyBinding::new("secondary-v", input::FieldPaste, Some("TextField")),
        KeyBinding::new("secondary-c", input::FieldCopy, Some("TextField")),
        KeyBinding::new("secondary-x", input::FieldCut, Some("TextField && code_input")),
        KeyBinding::new("secondary-z", input::FieldUndo, Some("TextField && code_input")),
        KeyBinding::new("secondary-shift-z", input::FieldRedo, Some("TextField && code_input")),
        KeyBinding::new("secondary-]", IndentLine, Some("TextField && code_input")),
        KeyBinding::new("secondary-[", OutdentLine, Some("TextField && code_input")),
        KeyBinding::new("secondary-/", ToggleComment, Some("TextField && sql_code_input")),
        KeyBinding::new("enter", input::FieldSubmit, Some("TextField")),
        KeyBinding::new("shift-enter", input::FieldNewline, Some("TextField && multiline")),
        KeyBinding::new("enter", input::FieldNewline, Some("TextField && modifier_submits")),
        KeyBinding::new("secondary-enter", input::FieldSubmit, Some("TextField && modifier_submits")),
        KeyBinding::new("secondary-shift-enter", input::FieldSubmitAtCursor, Some("TextField && sql_code_input")),
        KeyBinding::new("tab", input::FieldCompleteTab, Some("TextField && code_completion")),
        KeyBinding::new("enter", input::FieldCompleteEnter, Some("TextField && code_completion")),
        KeyBinding::new("escape", input::FieldEscape, Some("TextField")),
        // Database workspace
        KeyBinding::new("secondary-shift-o", OpenDatabaseObject, Some("DatabaseWorkspace && !Picker")),
        KeyBinding::new("secondary-p", OpenDatabaseObject, Some("DatabaseWorkspace && !Picker")),
        KeyBinding::new("tab", DatabaseFocusNext, Some("DatabaseWorkspace && !Picker && !code_completion")),
        KeyBinding::new("shift-tab", DatabaseFocusPrevious, Some("DatabaseWorkspace && !Picker")),
        KeyBinding::new("escape", database_keys::CancelDatabaseWork, Some("DatabaseWorkspace && !Picker")),
        KeyBinding::new("escape", database_keys::CancelDatabaseWork, Some("DatabaseWorkspace > TextField && !Picker && !code_completion")),
        KeyBinding::new("secondary-.", database_keys::CancelDatabaseWork, Some("DatabaseWorkspace && !Picker")),
        KeyBinding::new("secondary-r", database_keys::RefreshDatabaseData, Some("DatabaseWorkspace && !Picker")),
        KeyBinding::new("secondary-shift-r", database_keys::RefreshDatabaseSchema, Some("DatabaseWorkspace && !Picker")),
        KeyBinding::new("secondary-f", database_keys::SearchDatabaseRows, Some("DatabaseWorkspace && !Picker")),
        KeyBinding::new("secondary-shift-f", database_keys::FilterDatabaseRows, Some("DatabaseWorkspace && !Picker")),
        KeyBinding::new("enter", ActivateDatabaseToolbarControl, Some("DatabaseToolbar")),
        KeyBinding::new("space", ActivateDatabaseToolbarControl, Some("DatabaseToolbar")),
        KeyBinding::new("up", picker::PickPrev, Some("DatabaseParameterKindOptions")),
        KeyBinding::new("left", picker::PickPrev, Some("DatabaseParameterKindOptions")),
        KeyBinding::new("down", picker::PickNext, Some("DatabaseParameterKindOptions")),
        KeyBinding::new("right", picker::PickNext, Some("DatabaseParameterKindOptions")),
        KeyBinding::new("up", picker::PickPrev, Some("Picker")),
        KeyBinding::new("down", picker::PickNext, Some("Picker")),
        KeyBinding::new("enter", picker::PickConfirm, Some("Picker")),
        KeyBinding::new("escape", picker::PickDismiss, Some("Picker")),
        KeyBinding::new("backspace", picker::PickBackspace, Some("Picker")),
        KeyBinding::new("delete", picker::PickDelete, Some("Picker")),
        KeyBinding::new("left", picker::PickLeft, Some("Picker")),
        KeyBinding::new("right", picker::PickRight, Some("Picker")),
        KeyBinding::new("home", picker::PickHome, Some("Picker")),
        KeyBinding::new("end", picker::PickEnd, Some("Picker")),
        KeyBinding::new("shift-left", picker::PickSelectLeft, Some("Picker")),
        KeyBinding::new("shift-right", picker::PickSelectRight, Some("Picker")),
        KeyBinding::new("shift-home", picker::PickSelectHome, Some("Picker")),
        KeyBinding::new("shift-end", picker::PickSelectEnd, Some("Picker")),
        KeyBinding::new("secondary-a", picker::PickSelectAll, Some("Picker")),
        KeyBinding::new("secondary-v", picker::PickPaste, Some("Picker")),
        KeyBinding::new("secondary-c", picker::PickCopy, Some("Picker")),
        KeyBinding::new("secondary-x", picker::PickCut, Some("Picker")),
    ]);
    #[cfg(not(target_os = "macos"))]
    cx.bind_keys([KeyBinding::new("ctrl-y", input::FieldRedo, Some("TextField && code_input"))]);
}

fn main() {
    let arg = std::env::args_os().nth(1);
    let is = |name: &str| arg.as_ref().is_some_and(|a| a == name);
    if is(workbench::BACKGROUND_BACKUPS_ARG) {
        std::process::exit(workbench::run_database_backups_cli(std::env::args_os().skip(2)));
    }
    if is(workbench::CHECK_DATABASE_DRIVER_ARG) {
        std::process::exit(workbench::check_database_driver_cli(std::env::args_os().skip(2)));
    }
    if is(workbench::CHECK_DATABASE_WRITE_POLICY_ARG) {
        std::process::exit(workbench::check_database_write_policy_cli(std::env::args_os().skip(2)));
    }
    if is(workbench::CHECK_DATABASE_AUDIT_ENROLLMENT_ARG) {
        std::process::exit(workbench::check_database_audit_enrollment(std::env::args_os().skip(2)));
    }
    if is(workbench::CHECK_DATABASE_CLIENT_CONNECTION_ARG) {
        let code = workbench::run_database_client_check(std::env::args_os().skip(2), std::io::stdin().lock(), std::io::stdout().lock());
        std::process::exit(i32::from(code));
    }
    if is(workbench::SEND_DATABASE_AUDIT_HEARTBEAT_ARG) {
        std::process::exit(workbench::send_database_audit_heartbeat(std::env::args_os().skip(2)));
    }

    // `dataflect <file>`: open a local SQLite database at startup.
    let open_path = std::env::args_os()
        .nth(1)
        .filter(|a| !a.to_string_lossy().starts_with('-'))
        .map(std::path::PathBuf::from)
        .map(|p| std::fs::canonicalize(&p).unwrap_or(p));
    let app = Application::new().with_assets(Assets);
    app.run(move |cx: &mut App| {
        bind_keys(cx);
        cx.on_action(|_: &Quit, cx| cx.quit());
        cx.set_global(ActiveTheme(theme::DARK));
        cx.set_global(settings::Settings::default());
        system_prefs::refresh(cx);
        let window = cx
            .open_window(
                WindowOptions {
                    window_bounds: Some(gpui::WindowBounds::Windowed(gpui::Bounds::centered(None, size(px(1360.), px(860.)), cx))),
                    titlebar: Some(TitlebarOptions {
                        title: Some("Dataflect".into()),
                        appears_transparent: cfg!(any(target_os = "macos", target_os = "windows")),
                        traffic_light_position: Some(gpui::point(px(12.), px(12.))),
                    }),
                    window_min_size: Some(size(px(720.), px(480.))),
                    ..Default::default()
                },
                |window, cx| cx.new(|cx| Workbench::new(window, cx)),
            )
            .expect("could not open window");
        window
            .update(cx, |wb, window, cx| {
                if let Some(path) = open_path.clone()
                    && let Err(error) = wb.open_sqlite(path, window, cx)
                {
                    wb.notify(workbench::NoticeSource::App, workbench::Notice::Error(error.into()));
                }
                wb.focus(window, cx);
                cx.activate(true);
            })
            .ok();
        #[cfg(any(target_os = "macos", windows))]
        workbench::a11y::attach(window, cx);
        workbench::start_database_recovery_jobs(cx);
        workbench::start_database_ssh_masters(cx);
        workbench::start_database_audit_heartbeat(cx);
    });
}
