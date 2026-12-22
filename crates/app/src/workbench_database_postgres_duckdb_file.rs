//! Opening a local DuckDB file: the file picker, the checks on the chosen path, and the read-only connection.
//!
//! A DuckDB file is chosen as a SQLite file is (`DatabasePage::open_file`): one regular file, never a link or a
//! folder, named by its canonical absolute path. It is not saved as a profile and has no password, so nothing here
//! touches the keychain, and no failure asks for a password, TLS trust or an SSH host key.

use std::path::Path;

use super::*;

/// The endpoint for the DuckDB file the user chose, or `None` when it is not a regular file this connection can name.
///
/// The chosen path itself must be a regular file: a link is refused even when it points at one, as `open_sqlite`
/// refuses it, so the connection reads the file the user picked and not wherever a link leads later. The canonical
/// path is checked again, because a folder on the way may have been swapped for a link meanwhile.
pub(super) fn duckdb_endpoint(chosen: &Path) -> Option<Endpoint> {
    let regular = |path: &Path| std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_file());
    if !chosen.is_absolute() || !regular(chosen) {
        return None;
    }
    let canonical = std::fs::canonicalize(chosen).ok()?;
    if !regular(&canonical) {
        return None;
    }
    Endpoint::duckdb(&canonical)
}

impl DatabasePage {
    /// Whether a DuckDB file may be chosen now: as for a SQLite file, and with no server work running, which a new
    /// connection would cancel.
    fn can_open_duckdb_file(&self, cx: &Context<Self>) -> bool {
        self.can_open_sqlite_file(cx) && !self.postgres.running() && self.query_cancel.is_none() && self.sqlite_recovery_work.is_none()
    }

    /// Ask for a DuckDB file, then open it read-only.
    pub(super) fn open_duckdb_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.dismiss_postgres_picker(window, cx);
        if !self.can_open_duckdb_file(cx) {
            return;
        }
        self.choosing_file = true;
        let response =
            cx.prompt_for_paths(gpui::PathPromptOptions { files: true, directories: false, multiple: false, prompt: Some(t("Open DuckDB file…").into()) });
        cx.spawn_in(window, async move |this, cx| {
            let chosen = response.await;
            this.update_in(cx, |page, window, cx| {
                page.choosing_file = false;
                match chosen {
                    Ok(Ok(Some(paths))) => {
                        if let Some(path) = paths.into_iter().next() {
                            page.connect_duckdb_file(path, window, cx);
                        }
                    }
                    Ok(Err(_)) => page.postgres.notice = Some(Notice::Failed(driver::ProbeError::ReadIssue(driver::ReadIssue::FileUnavailable))),
                    _ => {}
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// Check the chosen path away from the interface thread, then connect to it as a read-only DuckDB file.
    pub(super) fn connect_duckdb_file(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_open_duckdb_file(cx) {
            return;
        }
        let (id, _) = self.postgres.start_work(WorkKind::Connecting);
        let task = cx.background_spawn(async move { duckdb_endpoint(&path) });
        cx.spawn_in(window, async move |this, cx| {
            let endpoint = task.await;
            this.update_in(cx, |page, window, cx| {
                if !page.postgres.finish_work(id) {
                    return;
                }
                match endpoint {
                    Some(endpoint) => {
                        let target = ConnectionTarget { endpoint, ca: None, profile: None, lease: None };
                        page.connect_postgres_for_job(target, String::new(), PasswordOrigin::LocalFile, None, window, cx);
                    }
                    None => page.postgres.notice = Some(Notice::Failed(driver::ProbeError::ReadIssue(driver::ReadIssue::FileUnavailable))),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }
}
