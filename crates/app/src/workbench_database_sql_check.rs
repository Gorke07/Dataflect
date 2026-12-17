//! Prepare the selected statement and show diagnostics independently of query results.

use gpui::{EntityId, WeakEntity};

use super::*;

pub(super) enum Outcome {
    Valid,
    Issue(String, Option<usize>),
}

pub(super) struct Check {
    field: WeakEntity<TextField>,
    draft: String,
    message: String,
    position: Option<usize>,
    token: QueryCancellation,
    go: FocusHandle,
    dismiss: FocusHandle,
}

impl Drop for Check {
    fn drop(&mut self) {
        self.token.cancel();
    }
}

fn line_column(draft: &str, offset: usize) -> (usize, usize) {
    let prefix = &draft[..offset];
    let line = 1 + prefix.bytes().filter(|&byte| byte == b'\n').count();
    let column = 1 + prefix.rsplit('\n').next().unwrap_or_default().chars().count();
    (line, column)
}

impl DatabasePage {
    pub(super) fn clear_sql_check(&mut self, owner: EntityId, cx: &mut Context<Self>) {
        if self.sql_check.as_ref().is_some_and(|check| check.field.entity_id() == owner) {
            self.sql_check = None;
            cx.notify();
        }
    }

    pub(super) fn check_sqlite_sql(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.sqlite_sql_available(cx) {
            return;
        }
        let (Some(field), Some(catalog)) = (self.active_sql().cloned(), self.catalog.as_ref()) else { return };
        let path = catalog.path.clone();
        let identity = catalog.identity.clone();
        self.start_sql_check(
            field,
            database::SqlDialect::Sqlite,
            move |sql, token| {
                let current = || SqliteFileIdentity::read(&path).ok().as_ref() == Some(&identity);
                let changed = || Outcome::Issue(t("The SQLite file changed. Reopen it before checking SQL.").to_owned(), None);
                if !current() {
                    return changed();
                }
                let result = database::sqlite_check_statement(&path, &sql, &token);
                if !current() {
                    return changed();
                }
                match result {
                    Ok(None) => Outcome::Valid,
                    Ok(Some(issue)) => Outcome::Issue(issue.message, issue.byte_offset),
                    Err(error) => Outcome::Issue(t(&error.to_string()).to_owned(), None),
                }
            },
            window,
            cx,
        );
    }

    pub(super) fn start_sql_check(
        &mut self,
        field: Entity<TextField>,
        dialect: database::SqlDialect,
        run: impl FnOnce(String, QueryCancellation) -> Outcome + Send + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let editor = field.read(cx);
        let range = match sql_scope::resolve(editor, dialect) {
            Ok(Some(sql_scope::Scope::Selection(_))) => Some(editor.code_selection_or_cursor()),
            Ok(Some(sql_scope::Scope::Statement { range, .. })) => Some(range),
            Ok(None) | Err(()) => None,
        };
        let draft = editor.text().to_owned();
        let token = QueryCancellation::default();
        let owner = field.entity_id();
        self.sql_check = Some(Check {
            field: field.downgrade(),
            draft,
            message: if range.is_some() { t("Checking SQL…") } else { sql_scope::unavailable() }.into(),
            position: None,
            token: token.clone(),
            go: cx.focus_handle(),
            dismiss: cx.focus_handle(),
        });
        cx.notify();
        let Some(range) = range else { return };
        let sql = field.read(cx).text()[range.clone()].to_owned();
        let worker_token = token.clone();
        let task = self.spawn_sql_read(move || run(sql, worker_token), cx);
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |page, _, cx| {
                if token.is_cancelled() {
                    return;
                }
                let Some(check) = page.sql_check.as_mut().filter(|check| check.field.entity_id() == owner) else { return };
                let Some(field) = check.field.upgrade() else { return };
                if check.draft != field.read(cx).text() {
                    page.clear_sql_check(owner, cx);
                } else {
                    check.message = match result {
                        Outcome::Valid => {
                            let (line, column) = line_column(&check.draft, range.start);
                            tf("SQL prepared successfully from line {}, column {}.", &[&line, &column])
                        }
                        Outcome::Issue(message, relative) => {
                            check.position = relative
                                .filter(|offset| *offset <= range.len())
                                .map(|offset| range.start + offset)
                                .filter(|offset| check.draft.is_char_boundary(*offset));
                            if let Some(offset) = check.position {
                                let (line, column) = line_column(&check.draft, offset);
                                tf("Line {}, column {}. {}", &[&line, &column, &message])
                            } else {
                                message
                            }
                        }
                    };
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub(super) fn sql_check_panel(&self, field: &Entity<TextField>, p: &Palette, cx: &mut Context<Self>) -> Option<AnyElement> {
        let owner = field.entity_id();
        let check = self.sql_check.as_ref().filter(|check| check.field.entity_id() == owner && check.draft == field.read(cx).text())?;
        Some(
            div()
                .id("database-sql-check-result")
                .debug_selector(|| "database-sql-check-result".into())
                .relative()
                .flex()
                .flex_none()
                .flex_wrap()
                .items_center()
                .gap(px(6.))
                .px(px(8.))
                .py(px(4.))
                .child(control(Control::live_status(t("Database Manager"), "database-sql-check-message", check.message.clone())))
                .child(div().min_w(px(140.)).flex_1().whitespace_normal().child(check.message.clone()))
                .when(check.position.is_some(), |row| {
                    row.child(inspector::inspector_button("database-sql-check-go", t("Go to issue"), &check.go, false, p, cx, move |page, window, cx| {
                        if let Some(check) = page.sql_check.as_ref().filter(|check| check.field.entity_id() == owner)
                            && let Some(field) = check.field.upgrade()
                            && check.draft == field.read(cx).text()
                            && let Some(position) = check.position
                        {
                            field.update(cx, |field, cx| field.move_to(position, cx));
                            window.focus(&field.focus_handle(cx));
                        }
                    }))
                })
                .child(inspector::inspector_button("database-sql-check-dismiss", t("Dismiss"), &check.dismiss, false, p, cx, move |page, window, cx| {
                    if let Some(field) = page.sql_check.as_ref().filter(|check| check.field.entity_id() == owner).and_then(|check| check.field.upgrade()) {
                        page.clear_sql_check(owner, cx);
                        window.focus(&field.focus_handle(cx));
                        cx.notify();
                    }
                }))
                .into_any_element(),
        )
    }
}

#[cfg(test)]
#[path = "workbench_database_sql_check_tests.rs"]
pub(super) mod tests;
