//! Save Markdown notes next to independently executed read-only SQL cells.

use std::io::Read;

use database::{Preview, SqlReadMode, SqlReadOutcome};
use serde::{Deserialize, Serialize};

use super::{inspector::inspector_button, *};
use crate::a11y_controls::said;

const MAX_CELLS: usize = 24;
const MAX_FILE_BYTES: usize = 256 * 1024;

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Document {
    version: u32,
    cells: Vec<Draft>,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", content = "source", rename_all = "lowercase", deny_unknown_fields)]
enum Draft {
    Sql(String),
    Markdown(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Sql,
    Markdown,
}

impl Draft {
    fn split(self) -> (Kind, String) {
        match self {
            Self::Sql(text) => (Kind::Sql, text),
            Self::Markdown(text) => (Kind::Markdown, text),
        }
    }
}

struct NotebookCell {
    kind: Kind,
    input: Entity<TextField>,
    _observer: Subscription,
    first: FocusHandle,
    remove: FocusHandle,
    results_focus: FocusHandle,
    results_scroll: gpui::ScrollHandle,
    markdown_preview: bool,
    output: Option<CellOutput>,
}

struct CellOutput {
    connection: Connection,
    statement: String,
    result: Result<Preview, String>,
}

impl NotebookCell {
    fn new(draft: Draft, cx: &mut Context<DatabasePage>) -> Self {
        let (kind, text) = draft.split();
        let input = cx.new(|cx| {
            let label = match kind {
                Kind::Sql => t("Enter read-only SQL"),
                Kind::Markdown => t("Write Markdown notes"),
            };
            let mut field = TextField::new(label, cx).code_input().with_tab_stop();
            field.set_text(&text, cx);
            field
        });
        let observer = cx.observe(&input, |_, _, cx| cx.notify());
        Self {
            kind,
            input,
            _observer: observer,
            first: cx.focus_handle(),
            remove: cx.focus_handle(),
            results_focus: cx.focus_handle(),
            results_scroll: gpui::ScrollHandle::new(),
            markdown_preview: false,
            output: None,
        }
    }

    fn draft(&self, cx: &App) -> Draft {
        let text = self.input.read(cx).text().to_owned();
        match self.kind {
            Kind::Sql => Draft::Sql(text),
            Kind::Markdown => Draft::Markdown(text),
        }
    }
}

pub(super) struct Notebook {
    cells: Vec<NotebookCell>,
    visible: bool,
    saved: Vec<u8>,
    controls: [FocusHandle; 5],
    running: Option<(gpui::EntityId, QueryCancellation)>,
    notice: Option<String>,
}

impl Notebook {
    fn new(document: Document, cx: &mut Context<DatabasePage>) -> Self {
        let saved = serde_json::to_vec(&document).expect("notebook content can be serialized");
        Self {
            cells: document.cells.into_iter().map(|draft| NotebookCell::new(draft, cx)).collect(),
            visible: true,
            saved,
            controls: std::array::from_fn(|_| cx.focus_handle()),
            running: None,
            notice: None,
        }
    }

    pub(super) fn visible(&self) -> bool {
        self.visible
    }

    fn content(&self, cx: &App) -> Vec<u8> {
        serde_json::to_vec(&Document { version: 1, cells: self.cells.iter().map(|cell| cell.draft(cx)).collect() }).expect("notebook content can be serialized")
    }

    pub(super) fn render(&self, connection: Option<Connection>, p: &Palette, cx: &mut Context<DatabasePage>) -> AnyElement {
        let title = t("SQL notebook");
        let can_add = self.cells.len() < MAX_CELLS;
        let file_controls = self.running.is_none();
        div()
            .id("database-notebook-panel")
            .debug_selector(|| "database-notebook-panel".into())
            .flex()
            .flex_1()
            .flex_col()
            .min_h_0()
            .min_w_0()
            .gap(px(10.))
            .p(px(12.))
            .overflow_y_scroll()
            .on_key_down(cx.listener(|page, event: &gpui::KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" {
                    cx.stop_propagation();
                    page.toggle_notebook(window, cx);
                }
            }))
            .child(
                div()
                    .relative()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(6.))
                    .child(
                        div().relative().flex_1().child(said(t("Database Manager"), "database-notebook-title", accesskit::Role::Heading, title)).child(title),
                    )
                    .when(file_controls, |toolbar| {
                        toolbar
                            .child(inspector_button(
                                "database-notebook-open",
                                t("Open notebook…"),
                                &self.controls[0],
                                false,
                                p,
                                cx,
                                DatabasePage::open_notebook,
                            ))
                            .child(inspector_button(
                                "database-notebook-save",
                                t("Save notebook as…"),
                                &self.controls[1],
                                false,
                                p,
                                cx,
                                DatabasePage::save_notebook,
                            ))
                    })
                    .child(inspector_button("database-notebook-close", t("Close"), &self.controls[2], false, p, cx, DatabasePage::toggle_notebook)),
            )
            .when_some(self.notice.clone(), |book, notice| {
                book.child(
                    div().relative().child(control(Control::live_status(t("Database Manager"), "database-notebook-status", notice.clone()))).child(notice),
                )
            })
            .when(connection.is_none(), |book| book.child(div().text_color(c(p.text_muted)).child(t("Connect to a database to run SQL cells."))))
            .children(self.cells.iter().enumerate().map(|(index, cell)| self.render_cell(index, cell, connection.as_ref(), p, cx)))
            .when(can_add, |book| {
                book.child(
                    div()
                        .flex()
                        .gap(px(6.))
                        .child(inspector_button("notebook-add-sql", t("Add SQL cell"), &self.controls[3], false, p, cx, |page, window, cx| {
                            page.add_notebook_cell(Draft::Sql(String::new()), window, cx);
                        }))
                        .child(inspector_button("notebook-add-markdown", t("Add Markdown cell"), &self.controls[4], false, p, cx, |page, window, cx| {
                            page.add_notebook_cell(Draft::Markdown(String::new()), window, cx);
                        })),
                )
            })
            .into_any_element()
    }

    fn render_cell(&self, index: usize, cell: &NotebookCell, connection: Option<&Connection>, p: &Palette, cx: &mut Context<DatabasePage>) -> AnyElement {
        let id = cell.input.entity_id();
        let running = self.running.as_ref().is_some_and(|(running, _)| *running == id);
        let sql = cell.kind == Kind::Sql;
        let text = cell.input.read(cx).text();
        let has_source = !text.trim().is_empty();
        let output = cell.output.as_ref().filter(|output| connection == Some(&output.connection) && output.statement == text);
        let title = tf("{0} · {1}", &[&if sql { t("SQL") } else { t("Markdown") }, &(index + 1)]);
        let content = if cell.markdown_preview {
            let blocks = crate::markdown::parse(text);
            let block_id = format!("notebook-markdown-{index}");
            div()
                .flex()
                .flex_col()
                .gap(px(6.))
                .p(px(8.))
                .children(crate::markdown::untrusted_document_view(&blocks, &block_id, p, |_, _, _| {}))
                .into_any_element()
        } else {
            let semantic_id = format!("notebook-input-{index}");
            div()
                .id(SharedString::from(semantic_id.clone()))
                .debug_selector(move || semantic_id.clone())
                .flex_none()
                .relative()
                .h(px(95.))
                .border_1()
                .border_color(c(p.border))
                .child(control(
                    Control::new(t("Database Manager"), format!("notebook-edit-{index}"), accesskit::Role::TextInput, &title)
                        .focus(cell.input.focus_handle(cx)),
                ))
                .child(cell.input.clone())
                .into_any_element()
        };
        div()
            .id(("notebook-cell", id))
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(5.))
            .border_1()
            .border_color(c(p.border))
            .bg(c(p.surface))
            .p(px(8.))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(6.))
                    .child(
                        div()
                            .relative()
                            .flex_1()
                            .child(said(t("Database Manager"), format!("notebook-cell-title-{index}"), accesskit::Role::Heading, &title))
                            .child(title),
                    )
                    .when(!sql || running || connection.is_some() && self.running.is_none() && has_source, |bar| {
                        let label = if running {
                            t("Cancel query")
                        } else if sql {
                            t("Run SQL cell")
                        } else if cell.markdown_preview {
                            t("Edit Markdown")
                        } else {
                            t("Preview Markdown")
                        };
                        bar.child(inspector_button(format!("notebook-cell-primary-{index}"), label, &cell.first, false, p, cx, move |page, window, cx| {
                            if running {
                                if let Some((_, cancellation)) = page.notebook.as_ref().and_then(|book| book.running.as_ref()).filter(|(owner, _)| *owner == id)
                                {
                                    cancellation.cancel();
                                    cx.notify();
                                }
                            } else if sql {
                                page.run_notebook_cell(id, window, cx);
                            } else {
                                page.toggle_notebook_markdown(id, window, cx);
                            }
                        }))
                    })
                    .when(self.cells.len() > 1 && !running, |bar| {
                        bar.child(inspector_button(
                            format!("notebook-cell-remove-{index}"),
                            t("Remove cell"),
                            &cell.remove,
                            false,
                            p,
                            cx,
                            move |page, window, cx| page.request_remove_notebook_cell(id, window, cx),
                        ))
                    }),
            )
            .child(content)
            .when_some(output, |panel, output| {
                panel.child(match &output.result {
                    Ok(preview) => notebook_preview(index, cell, preview, p),
                    Err(message) => div()
                        .relative()
                        .text_color(c(p.danger))
                        .child(control(Control::live_status(t("Database Manager"), format!("notebook-error-{index}"), message.clone())))
                        .child(message.clone())
                        .into_any_element(),
                })
            })
            .into_any_element()
    }
}

fn notebook_preview(index: usize, cell: &NotebookCell, preview: &Preview, p: &Palette) -> AnyElement {
    use accesskit::Role;
    let table = format!("notebook-table-{index}");
    let surface = t("Database Manager");
    let row = |number: usize, values: Vec<String>| {
        let key = format!("{table}-row-{number}");
        let label = if number == 0 { t("Columns").to_owned() } else { tf("Row {}", &[&number]) };
        div().relative().flex().child(control(Control::text(surface, key.clone(), Role::Row, label).child_of(&table))).children(
            values.into_iter().enumerate().map(|(column, value)| {
                let cell_key = format!("{key}-{column}");
                let semantic = if number == 0 {
                    Control::text(surface, cell_key, Role::ColumnHeader, value.clone())
                } else {
                    Control::text(surface, cell_key, Role::Cell, preview.columns[column].clone()).value(value.clone())
                };
                grid_cell_sized(value, number > 0, 140., p).relative().child(control(semantic.child_of(&key)))
            }),
        )
    };
    let visible = preview.rows.len().min(20);
    let count = grid::ResultCount::new(preview).label();
    let summary = if visible < preview.rows.len() { format!("{} · {}", count, tf("Showing {} loaded rows.", &[&visible])) } else { count };
    let scroll = cell.results_scroll.clone();
    div()
        .id(("notebook-results", index))
        .debug_selector(move || format!("notebook-results-{index}"))
        .relative()
        .flex()
        .flex_col()
        .min_w_0()
        .child(control(Control::live_status(surface, format!("{table}-count"), summary.clone())))
        .child(summary)
        .child(
            div()
                .id(("notebook-result-grid", index))
                .relative()
                .overflow_x_scroll()
                .track_scroll(&scroll)
                .track_focus(&cell.results_focus.clone().tab_stop(true))
                .border_1()
                .border_color(c(p.border))
                .focus(|area| area.border_color(c(p.accent)))
                .child(control(Control::text(surface, table.clone(), Role::Table, t("Query results")).focus(cell.results_focus.clone())))
                .child(row(0, preview.columns.clone()))
                .children(preview.rows.iter().take(visible).enumerate().map(|(index, values)| row(index + 1, values.iter().map(cell_text).collect())))
                .on_key_down(move |event, window, cx| {
                    if event.keystroke.modifiers.modified() {
                        return;
                    }
                    let delta = match event.keystroke.key.as_str() {
                        "left" => px(140.),
                        "right" => px(-140.),
                        _ => return,
                    };
                    let offset = scroll.offset();
                    scroll.set_offset(gpui::point((offset.x + delta).clamp(-scroll.max_offset().width, px(0.)), offset.y));
                    window.refresh();
                    cx.stop_propagation();
                }),
        )
        .into_any_element()
}

#[derive(PartialEq, Eq)]
pub(super) enum Connection {
    Sqlite(SqliteFileIdentity),
    Server(gpui::EntityId),
}

impl DatabasePage {
    pub(super) fn can_open_notebook(&self, cx: &App) -> bool {
        !self.busy
            && !self.choosing_file
            && self.a11y_picker().is_none()
            && !self.postgres.notebook_unavailable()
            && (!self.postgres.connected() || self.document_switch_allowed(cx))
    }

    pub(super) fn toggle_notebook(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(book) = &mut self.notebook
            && book.visible
        {
            book.visible = false;
            if let Some((_, cancel)) = &book.running {
                cancel.cancel();
            }
            window.focus(&self.toolbar_focus[ToolbarAction::Notebook as usize]);
            cx.notify();
            return;
        }
        if !self.can_open_notebook(cx) {
            return;
        }
        let notebook = self
            .notebook
            .get_or_insert_with(|| Notebook::new(Document { version: 1, cells: vec![Draft::Markdown(String::new()), Draft::Sql(String::new())] }, cx));
        notebook.visible = true;
        window.focus(&notebook.cells[0].input.focus_handle(cx));
        cx.notify();
    }

    fn request_remove_notebook_cell(&mut self, id: gpui::EntityId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(book) = self.notebook.as_ref().filter(|book| book.visible && book.cells.len() > 1) else { return };
        let Some((index, cell)) = book.cells.iter().enumerate().find(|(_, cell)| cell.input.entity_id() == id) else { return };
        let text = cell.input.read(cx).text().to_owned();
        if text.is_empty() {
            self.remove_notebook_cell(id, &text, window, cx);
            return;
        }
        let answer = crate::question::Question::new(gpui::PromptLevel::Warning, tf("Remove notebook cell {}?", &[&(index + 1)]))
            .cancel(t("Cancel"))
            .button(t("Remove cell"))
            .ask(window, cx);
        cx.spawn_in(window, async move |this, cx| {
            if answer.await == Some(1) {
                this.update_in(cx, |page, window, cx| page.remove_notebook_cell(id, &text, window, cx)).ok();
            }
        })
        .detach();
    }

    fn remove_notebook_cell(&mut self, id: gpui::EntityId, expected: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(book) =
            self.notebook.as_mut().filter(|book| book.visible && book.cells.len() > 1 && !book.running.as_ref().is_some_and(|(owner, _)| *owner == id))
        else {
            return;
        };
        let Some(index) = book.cells.iter().position(|cell| cell.input.entity_id() == id && cell.input.read(cx).text() == expected) else { return };
        book.cells.remove(index);
        let next = &book.cells[index.min(book.cells.len() - 1)];
        window.focus(&if next.markdown_preview { next.first.clone() } else { next.input.focus_handle(cx) });
        cx.notify();
    }

    fn add_notebook_cell(&mut self, draft: Draft, window: &mut Window, cx: &mut Context<Self>) {
        let Some(book) = self.notebook.as_mut().filter(|book| book.cells.len() < MAX_CELLS) else { return };
        let cell = NotebookCell::new(draft, cx);
        window.focus(&cell.input.focus_handle(cx));
        book.cells.push(cell);
        cx.notify();
    }

    fn toggle_notebook_markdown(&mut self, id: gpui::EntityId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(cell) = self.notebook.as_mut().and_then(|book| book.cells.iter_mut().find(|cell| cell.input.entity_id() == id && cell.kind == Kind::Markdown))
        else {
            return;
        };
        cell.markdown_preview = !cell.markdown_preview;
        if !cell.markdown_preview {
            window.focus(&cell.input.focus_handle(cx));
        }
        cx.notify();
    }

    pub(super) fn notebook_connection(&self) -> Option<Connection> {
        self.postgres.notebook_owner().map(Connection::Server).or_else(|| self.catalog.as_ref().map(|catalog| Connection::Sqlite(catalog.identity.clone())))
    }

    fn run_notebook_cell(&mut self, id: gpui::EntityId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(book) = self.notebook.as_ref().filter(|book| book.visible && book.running.is_none()) else { return };
        let Some(cell) = book.cells.iter().find(|cell| cell.input.entity_id() == id && cell.kind == Kind::Sql) else { return };
        let input = cell.input.read(cx).text().to_owned();
        if input.trim().is_empty() || !self.can_open_notebook(cx) {
            return;
        }
        let Some(connection) = self.notebook_connection() else { return };
        let cancellation = QueryCancellation::default();
        let task = match &connection {
            Connection::Server(_) => {
                let Some(task) = self.postgres.notebook_query(input.clone(), cancellation.clone(), cx) else { return };
                task
            }
            Connection::Sqlite(identity) => {
                let Some(catalog) = &self.catalog else { return };
                let path = catalog.path.clone();
                let identity = identity.clone();
                let sql = input.clone();
                let token = cancellation.clone();
                cx.background_spawn(async move {
                    if SqliteFileIdentity::read(&path).ok().as_ref() != Some(&identity) {
                        return Err(t("The SQLite file changed. Open it again.").into());
                    }
                    match database::sqlite_read_with_parameters(&path, &sql, SqlReadMode::Run, None, &token) {
                        Ok(SqlReadOutcome::Preview(preview)) => Ok(preview.preview),
                        Ok(SqlReadOutcome::Parameters(_)) => Err(t("Run parameterized queries in a SQL tab.").into()),
                        Err(error) => Err(error.to_string()),
                    }
                })
            }
        };
        if let Some(book) = &mut self.notebook {
            book.running = Some((id, cancellation.clone()));
        }
        cx.spawn_in(window, async move |this, cx| {
            let output = task.await;
            this.update_in(cx, |page, _, cx| {
                let current = page.notebook_connection();
                let Some(book) = page.notebook.as_mut().filter(|book| book.running.as_ref().is_some_and(|(owner, _)| *owner == id)) else { return };
                book.running = None;
                if cancellation.is_cancelled() {
                    book.notice = Some(t("Query cancelled.").into());
                } else if current.as_ref() == Some(&connection)
                    && let Some(cell) = book.cells.iter_mut().find(|cell| cell.input.entity_id() == id && cell.input.read(cx).text() == input)
                {
                    cell.output = Some(CellOutput { connection, statement: input, result: output });
                    book.notice = None;
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn open_notebook(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(book) = self.notebook.as_mut().filter(|book| book.running.is_none() && !self.choosing_file) else { return };
        if book.content(cx) != book.saved {
            book.notice = Some(t("Save the current notebook before opening another one.").into());
            cx.notify();
            return;
        }
        self.choosing_file = true;
        let prompt =
            cx.prompt_for_paths(gpui::PathPromptOptions { files: true, directories: false, multiple: false, prompt: Some(t("Open notebook…").into()) });
        cx.spawn_in(window, async move |this, cx| {
            let result = match prompt.await {
                Ok(Ok(Some(paths))) => {
                    if let Some(path) = paths.into_iter().next() {
                        cx.background_spawn(async move { read_notebook(&path) }).await.map(Some)
                    } else {
                        Ok(None)
                    }
                }
                Ok(Err(error)) => Err(error.to_string()),
                _ => Ok(None),
            };
            this.update_in(cx, |page, window, cx| {
                page.choosing_file = false;
                if let Some(book) = &mut page.notebook {
                    match result {
                        Ok(Some(document)) if book.content(cx) == book.saved => {
                            let mut notebook = Notebook::new(document, cx);
                            notebook.visible = book.visible;
                            if notebook.visible {
                                window.focus(&notebook.cells[0].input.focus_handle(cx));
                            }
                            page.notebook = Some(notebook);
                        }
                        Ok(Some(_)) => book.notice = Some(t("Save the current notebook before opening another one.").into()),
                        Err(error) => book.notice = Some(error),
                        Ok(None) => {}
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn save_notebook(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(book) = self.notebook.as_mut().filter(|book| book.running.is_none() && !self.choosing_file) else { return };
        let content = book.content(cx);
        if content.len() > MAX_FILE_BYTES {
            book.notice = Some(t("The notebook is too large to save.").into());
            cx.notify();
            return;
        }
        let directory = self.catalog.as_ref().and_then(|catalog| catalog.path.parent()).unwrap_or(Path::new("."));
        self.choosing_file = true;
        let prompt = cx.prompt_for_new_path(directory, Some("notebook.sqlbook"));
        cx.spawn_in(window, async move |this, cx| {
            let result = match prompt.await {
                Ok(Ok(Some(mut path))) => {
                    if path.extension().is_none() {
                        path.set_extension("sqlbook");
                    }
                    cx.background_spawn(async move {
                        export_file::publish_private_export(&path, &QueryCancellation::default(), |writer| writer.write_all(&content))
                            .map(|()| Some(content))
                            .map_err(|error| error.to_string())
                    })
                    .await
                }
                Ok(Err(error)) => Err(error.to_string()),
                _ => Ok(None),
            };
            this.update_in(cx, |page, _, cx| {
                page.choosing_file = false;
                if let Some(book) = &mut page.notebook {
                    match result {
                        Ok(Some(saved)) => {
                            book.saved = saved;
                            book.notice = Some(t("Notebook saved.").into());
                        }
                        Err(error) => book.notice = Some(error),
                        Ok(None) => {}
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
}

fn read_notebook(path: &Path) -> Result<Document, String> {
    let metadata = std::fs::metadata(path).map_err(|error| error.to_string())?;
    let error = || t("The file is not a supported Dataflect notebook.").to_owned();
    if !metadata.is_file() || metadata.len() > MAX_FILE_BYTES as u64 {
        return Err(error());
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path).and_then(|file| file.take(MAX_FILE_BYTES as u64 + 1).read_to_end(&mut bytes)).map_err(|error| error.to_string())?;
    if bytes.len() > MAX_FILE_BYTES {
        return Err(error());
    }
    let notebook: Document = serde_json::from_slice(&bytes).map_err(|_| error())?;
    if notebook.version != 1 || !(1..=MAX_CELLS).contains(&notebook.cells.len()) {
        return Err(error());
    }
    Ok(notebook)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn notebook_announces_results_and_errors_and_confirms_cell_removal(cx: &mut gpui::TestAppContext) {
        use accesskit::Role;
        let _english = crate::i18n::LangGuard::set("en");
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("notebook.sqlite");
        rusqlite::Connection::open(&path).unwrap().execute_batch("CREATE TABLE notes(id INTEGER)").unwrap();
        let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
        cx.simulate_resize(gpui::size(px(1280.), px(900.)));
        workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
        cx.run_until_parked();
        let click = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
            let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("missing {selector}"));
            cx.simulate_click(bounds.center(), gpui::Modifiers::none());
            cx.run_until_parked();
        };
        let page = workbench.read_with(cx, |workbench, _| match workbench.tabs.page.clone() {
            Some(Page::Database(page)) => page,
            _ => panic!("missing database page"),
        });
        click(cx, "sqlite-open");
        cx.simulate_path_selection(Some(vec![path]));
        cx.run_until_parked();
        click(cx, "database-notebook");
        click(cx, "notebook-input-1");
        cx.simulate_input("SELECT 'Istanbul' AS city, 42 AS count");
        click(cx, "notebook-cell-primary-1");
        let tree = workbench.update_in(cx, |wb, window, cx| wb.a11y_snapshot(window, cx)).to_tree();
        let (_, table) = tree.nodes.iter().find(|(_, node)| node.role() == Role::Table && node.label() == Some("Query results")).expect("notebook table");
        let get_row = |label: &str| {
            tree.nodes
                .iter()
                .find(|(id, node)| table.children().contains(id) && node.role() == Role::Row && node.label() == Some(label))
                .expect("notebook result row")
                .1
                .clone()
        };
        let header = get_row("Columns");
        let first = get_row("Row 1");
        assert!(tree.nodes.iter().any(|(id, node)| header.children().contains(id) && node.role() == Role::ColumnHeader && node.label() == Some("city")));
        assert!(
            tree.nodes.iter().any(|(id, node)| first.children().contains(id)
                && node.role() == Role::Cell
                && node.label() == Some("city")
                && node.value() == Some("Istanbul"))
        );
        let invalid = "SELECT * FROM missing_notebook_table";
        page.update_in(cx, |page, _, cx| page.notebook.as_ref().unwrap().cells[1].input.update(cx, |input, cx| input.set_text_at_end(invalid, cx)));
        cx.run_until_parked();
        click(cx, "notebook-cell-primary-1");
        let tree = workbench.update_in(cx, |wb, window, cx| wb.a11y_snapshot(window, cx)).to_tree();
        assert!(tree.nodes.iter().any(|(_, node)| node.role() == Role::Status
            && node.label().is_some_and(|label| label.contains("missing_notebook_table"))
            && node.live() == Some(accesskit::Live::Polite)));
        page.update_in(cx, |page, window, _| window.focus(&page.notebook.as_ref().unwrap().cells[1].remove));
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        crate::question::cancel_keeps_focus(&workbench, cx, "Cancel");
        page.read_with(cx, |page, cx| assert_eq!(page.notebook.as_ref().unwrap().cells[1].input.read(cx).text(), invalid));
        cx.simulate_keystrokes("space");
        cx.run_until_parked();
        cx.simulate_prompt_answer("Remove cell");
        cx.run_until_parked();
        page.update_in(cx, |page, window, cx| {
            let cells = &page.notebook.as_ref().unwrap().cells;
            assert_eq!(cells.len(), 1);
            assert!(cells[0].input.focus_handle(cx).is_focused(window));
        });
    }
}
