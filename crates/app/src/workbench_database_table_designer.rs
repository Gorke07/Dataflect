//! Visual CREATE TABLE drafting for the connected database dialect.

use std::collections::BTreeSet;

use database::SqlDialect;

use super::{inspector::inspector_button, related_record::quote_identifier, *};
use crate::a11y_controls::said;

#[derive(Clone, Copy, PartialEq, Eq)]
enum DataType {
    Text,
    Integer,
    Decimal,
    Boolean,
    DateTime,
    Binary,
}

impl DataType {
    const ALL: [Self; 6] = [Self::Text, Self::Integer, Self::Decimal, Self::Boolean, Self::DateTime, Self::Binary];

    fn sql(self, dialect: SqlDialect) -> &'static str {
        match (self, dialect) {
            (Self::Text, SqlDialect::SqlServer) => "NVARCHAR(255)",
            (Self::Text, SqlDialect::Mysql) => "VARCHAR(255)",
            (Self::Text, _) => "TEXT",
            (Self::Integer, SqlDialect::Sqlite) => "INTEGER",
            (Self::Integer, _) => "BIGINT",
            (Self::Decimal, SqlDialect::Sqlite) => "NUMERIC",
            (Self::Decimal, _) => "DECIMAL(18,4)",
            (Self::Boolean, SqlDialect::Sqlite | SqlDialect::SqlServer) => "BIT",
            (Self::Boolean, _) => "BOOLEAN",
            (Self::DateTime, SqlDialect::Sqlite) => "TEXT",
            (Self::DateTime, SqlDialect::Postgres) => "TIMESTAMP WITH TIME ZONE",
            (Self::DateTime, SqlDialect::SqlServer) => "DATETIME2",
            (Self::DateTime, _) => "DATETIME",
            (Self::Binary, SqlDialect::Postgres) => "BYTEA",
            (Self::Binary, SqlDialect::SqlServer | SqlDialect::Mysql) => "VARBINARY(255)",
            (Self::Binary, _) => "BLOB",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Text => t("Text"),
            Self::Integer => t("Integer"),
            Self::Decimal => t("Decimal"),
            Self::Boolean => t("Boolean"),
            Self::DateTime => t("Date and time"),
            Self::Binary => t("Binary"),
        }
    }
}

struct Column {
    id: usize,
    name: Entity<TextField>,
    default: Entity<TextField>,
    data_type: DataType,
    not_null: bool,
    primary_key: bool,
    unique: bool,
    buttons: [FocusHandle; 7],
    _watch: [Subscription; 2],
}

impl Column {
    fn new(id: usize, cx: &mut Context<DatabasePage>) -> Self {
        let name = cx.new(|cx| TextField::new(t("Column name"), cx).with_tab_stop());
        let default = cx.new(|cx| TextField::new(t("Default value"), cx).with_tab_stop());
        let watch_name = cx.observe(&name, |page, _, cx| page.table_designer_changed(cx));
        let watch_default = cx.observe(&default, |page, _, cx| page.table_designer_changed(cx));
        Self {
            id,
            name,
            default,
            data_type: DataType::Text,
            not_null: false,
            primary_key: false,
            unique: false,
            buttons: std::array::from_fn(|_| cx.focus_handle()),
            _watch: [watch_name, watch_default],
        }
    }
}

pub(super) struct Designer {
    dialect: SqlDialect,
    schema: Option<String>,
    table: Entity<TextField>,
    columns: Vec<Column>,
    next_id: usize,
    type_menu: Option<usize>,
    copied: bool,
    add: FocusHandle,
    close: FocusHandle,
    copy: FocusHandle,
    types: [FocusHandle; DataType::ALL.len()],
    _watch: Subscription,
}

impl Designer {
    fn new(dialect: SqlDialect, schema: Option<String>, cx: &mut Context<DatabasePage>) -> Self {
        let table = cx.new(|cx| TextField::new(t("Table name"), cx).with_tab_stop());
        let watch = cx.observe(&table, |page, _, cx| page.table_designer_changed(cx));
        Self {
            dialect,
            schema,
            table,
            columns: vec![Column::new(0, cx)],
            next_id: 1,
            type_menu: None,
            copied: false,
            add: cx.focus_handle(),
            close: cx.focus_handle(),
            copy: cx.focus_handle(),
            types: std::array::from_fn(|_| cx.focus_handle()),
            _watch: watch,
        }
    }

    fn ddl(&self, cx: &App) -> Result<String, &'static str> {
        let invalid_name = t("Enter a valid table name and distinct column names to preview DDL.");
        let dialect = self.dialect;
        let table = self.table.read(cx).text().trim();
        if !valid_name(table, dialect) {
            return Err(invalid_name);
        }
        let mut names = BTreeSet::new();
        let mut definitions = Vec::new();
        let mut key = Vec::new();
        for column in &self.columns {
            let name = column.name.read(cx).text().trim();
            let comparable = if dialect == SqlDialect::Postgres { name.to_owned() } else { name.to_lowercase() };
            if !valid_name(name, dialect) || !names.insert(comparable) {
                return Err(invalid_name);
            }
            let name = quote_identifier(name, dialect);
            let required = if column.not_null || column.primary_key { " NOT NULL" } else { "" };
            let unique = if column.unique { " UNIQUE" } else { "" };
            let default = default_clause(column.data_type, column.default.read(cx).text(), dialect)
                .ok_or_else(|| t("Enter a default value that matches the column type."))?;
            definitions.push(format!("    {name} {}{required}{unique}{default}", column.data_type.sql(dialect)));
            if column.primary_key {
                key.push(name);
            }
        }
        if !key.is_empty() {
            definitions.push(format!("    PRIMARY KEY ({})", key.join(", ")));
        }
        let table = quote_identifier(table, dialect);
        let table = self.schema.as_deref().map_or_else(|| table.clone(), |schema| format!("{}.{table}", quote_identifier(schema, dialect)));
        Ok(format!("CREATE TABLE {table} (\n{}\n);", definitions.join(",\n")))
    }

    pub(super) fn render(&self, compact: bool, p: &Palette, cx: &mut Context<DatabasePage>) -> AnyElement {
        let title = t("Table designer");
        let ddl = self.ddl(cx);
        let document = ddl.as_deref().unwrap_or_else(|message| message).to_owned();
        let columns = div()
            .flex()
            .flex_col()
            .min_w_0()
            .gap(px(10.))
            .p(px(12.))
            .id("table-designer-columns")
            .when_else(compact, |pane| pane.flex_none(), |pane| pane.flex_1().min_h_0().overflow_y_scroll())
            .child(designer_field("table-designer-name", t("Table name"), &self.table, p, cx))
            .child(div().font_weight(gpui::FontWeight::SEMIBOLD).child(t("Columns")))
            .children(self.columns.iter().enumerate().map(|(index, column)| self.render_column(index, column, p, cx)))
            .when(self.columns.len() < 12, |pane| {
                pane.child(div().flex().child(inspector_button("table-designer-add", t("Add column"), &self.add, false, p, cx, |page, window, cx| {
                    page.table_designer_action(DesignAction::Add, window, cx);
                })))
            });
        let preview = div()
            .flex()
            .flex_col()
            .flex_none()
            .min_h_0()
            .min_w_0()
            .gap(px(8.))
            .p(px(12.))
            .border_color(c(p.border))
            .when_else(compact, |panel| panel.w_full().border_t_1(), |panel| panel.w(gpui::relative(0.32)).border_l_1())
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(8.))
                    .child(div().flex_1().font_weight(gpui::FontWeight::SEMIBOLD).child(t("DDL preview")))
                    .when(self.copied, |bar| {
                        bar.child(control(Control::live_status(t("Database Manager"), "table-designer-copied", t("Copied to clipboard."))))
                            .child(t("Copied to clipboard."))
                    })
                    .when(ddl.is_ok(), |bar| {
                        bar.child(inspector_button("table-designer-copy", t("Copy DDL"), &self.copy, false, p, cx, |page, window, cx| {
                            page.table_designer_action(DesignAction::Copy, window, cx);
                        }))
                    }),
            )
            .child(
                div()
                    .id("table-designer-ddl")
                    .debug_selector(|| "table-designer-ddl".into())
                    .relative()
                    .min_h(px(100.))
                    .when(!compact, |ddl| ddl.flex_1().min_h_0().overflow_y_scroll())
                    .border_1()
                    .border_color(c(p.border))
                    .bg(c(p.surface))
                    .p(px(10.))
                    .font_family(ui::MONO_FONT)
                    .whitespace_normal()
                    .child(said(t("Database Manager"), "table-designer-sql", accesskit::Role::Document, document.clone()))
                    .children(
                        document
                            .lines()
                            .map(|line| div().pl(px(7. * line.len().saturating_sub(line.trim_start().len()) as f32)).child(line.trim_start().to_owned())),
                    ),
            );
        div()
            .id("database-table-designer")
            .debug_selector(|| "database-table-designer".into())
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .on_key_down(cx.listener(|page, event: &gpui::KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" {
                    cx.stop_propagation();
                    page.toggle_table_designer(window, cx);
                }
            }))
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .px(px(12.))
                    .py(px(6.))
                    .bg(c(p.surface))
                    .border_b_1()
                    .border_color(c(p.border))
                    .child(
                        div()
                            .relative()
                            .flex_1()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(said(t("Database Manager"), "table-designer-title", accesskit::Role::Heading, title))
                            .child(title),
                    )
                    .child(inspector_button("table-designer-close", t("Close"), &self.close, false, p, cx, DatabasePage::toggle_table_designer)),
            )
            .child(
                div()
                    .id("table-designer-workspace")
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .when(compact, |body| body.flex_col().overflow_y_scroll())
                    .child(columns)
                    .child(preview),
            )
            .into_any_element()
    }

    fn render_column(&self, index: usize, column: &Column, p: &Palette, cx: &mut Context<DatabasePage>) -> AnyElement {
        let id = column.id;
        let button = |key, label: &str, focus: &FocusHandle, selected, action, cx: &mut Context<DatabasePage>| {
            inspector_button(format!("{key}-{id}"), label, focus, selected, p, cx, move |page, window, cx| page.table_designer_action(action, window, cx))
        };
        div()
            .id(("table-designer-column", id))
            .flex()
            .flex_col()
            .gap(px(5.))
            .border_b_1()
            .border_color(c(p.border))
            .pb(px(6.))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(5.))
                    .child(designer_field(format!("table-designer-column-name-{id}"), &tf("Column {}", &[&(index + 1)]), &column.name, p, cx))
                    .child(button(
                        "designer-column-type",
                        &format!("{} · {}", column.data_type.label(), column.data_type.sql(self.dialect)),
                        &column.buttons[0],
                        self.type_menu == Some(id),
                        DesignAction::Types(id),
                        cx,
                    ))
                    .child(designer_field(
                        format!("designer-column-default-{id}"),
                        &tf("Default value for column {}", &[&(index + 1)]),
                        &column.default,
                        p,
                        cx,
                    )),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(5.))
                    .child(button(
                        "designer-column-required",
                        t("NOT NULL"),
                        &column.buttons[1],
                        column.not_null || column.primary_key,
                        DesignAction::Required(id),
                        cx,
                    ))
                    .child(button("designer-column-key", t("Primary key"), &column.buttons[2], column.primary_key, DesignAction::Key(id), cx))
                    .child(button("designer-column-unique", t("Unique"), &column.buttons[6], column.unique, DesignAction::Unique(id), cx))
                    .child(div().flex_1())
                    .when(index > 0, |bar| bar.child(button("designer-column-up", t("Move up"), &column.buttons[4], false, DesignAction::Move(id, -1), cx)))
                    .when(index + 1 < self.columns.len(), |bar| {
                        bar.child(button("designer-column-down", t("Move down"), &column.buttons[5], false, DesignAction::Move(id, 1), cx))
                    })
                    .when(self.columns.len() > 1, |bar| {
                        bar.child(button("designer-column-remove", t("Remove column"), &column.buttons[3], false, DesignAction::Remove(id), cx))
                    }),
            )
            .when(default_clause(column.data_type, column.default.read(cx).text(), self.dialect).is_none(), |row| {
                let message = t("Enter a default value that matches the column type.");
                row.child(
                    div()
                        .relative()
                        .text_color(c(p.danger))
                        .child(control(Control::live_status(t("Database Manager"), format!("designer-default-error-{id}"), message)))
                        .child(message),
                )
            })
            .when(self.type_menu == Some(id), |row| {
                row.child(div().flex().flex_wrap().gap(px(5.)).children(DataType::ALL.into_iter().enumerate().map(|(index, data_type)| {
                    inspector_button(
                        format!("designer-type-choice-{index}"),
                        data_type.label(),
                        &self.types[index],
                        column.data_type == data_type,
                        p,
                        cx,
                        move |page, window, cx| page.table_designer_action(DesignAction::SetType(id, data_type), window, cx),
                    )
                })))
            })
            .into_any_element()
    }
}

pub(super) fn designer_field(id: impl Into<SharedString>, label: &str, field: &Entity<TextField>, p: &Palette, cx: &App) -> AnyElement {
    let id = id.into();
    let debug_id = id.clone();
    div()
        .id(id.clone())
        .debug_selector(move || debug_id.to_string())
        .relative()
        .w(px(190.))
        .h(px(29.))
        .border_1()
        .border_color(c(p.border))
        .rounded(px(theme::radius::SM))
        .child(control(Control::new(t("Database Manager"), id.to_string(), accesskit::Role::TextInput, label).focus(field.focus_handle(cx))))
        .child(field.clone())
        .into_any_element()
}

fn default_clause(kind: DataType, input: &str, dialect: SqlDialect) -> Option<String> {
    if input.is_empty() {
        return Some(String::new());
    }
    let trimmed = input.trim();
    let literal = match kind {
        DataType::Text | DataType::DateTime if !input.chars().any(char::is_control) => {
            if dialect == SqlDialect::Mysql && input.contains('\\') {
                return None;
            }
            let escaped = input.replace('\'', "''");
            match dialect {
                SqlDialect::Postgres => format!("E'{}'", escaped.replace('\\', "\\\\")),
                SqlDialect::SqlServer => format!("N'{escaped}'"),
                _ => format!("'{escaped}'"),
            }
        }
        DataType::Integer => trimmed.parse::<i64>().ok()?.to_string(),
        DataType::Decimal => {
            let digits = trimmed.strip_prefix(['+', '-']).unwrap_or(trimmed);
            let (integer, fraction) = digits.split_once('.').unwrap_or((digits, ""));
            if integer.is_empty() || !integer.bytes().chain(fraction.bytes()).all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            trimmed.trim_end_matches('.').to_owned()
        }
        DataType::Boolean => {
            let value = match trimmed.to_ascii_lowercase().as_str() {
                "true" | "1" => true,
                "false" | "0" => false,
                _ => return None,
            };
            match dialect {
                SqlDialect::Sqlite | SqlDialect::SqlServer => u8::from(value).to_string(),
                _ if value => "TRUE".into(),
                _ => "FALSE".into(),
            }
        }
        _ => return None,
    };
    Some(format!(" DEFAULT {literal}"))
}

pub(super) fn valid_name(name: &str, dialect: SqlDialect) -> bool {
    !name.is_empty()
        && !name.chars().any(|ch| ch.is_control() || ext_manifest::is_deceptive(ch) || matches!(ch, '\u{2028}' | '\u{2029}'))
        && match dialect {
            SqlDialect::Postgres => name.len() <= 63,
            SqlDialect::Mysql => name.chars().count() <= 64,
            SqlDialect::SqlServer => name.encode_utf16().count() <= 128,
            _ => name.len() <= 512,
        }
}

#[derive(Clone, Copy)]
enum DesignAction {
    Add,
    Copy,
    Remove(usize),
    Move(usize, isize),
    Unique(usize),
    Types(usize),
    SetType(usize, DataType),
    Required(usize),
    Key(usize),
}

impl DatabasePage {
    pub(super) fn can_design_table(&self, cx: &App) -> bool {
        self.table_designer.is_some()
            || self.schema_diagram.is_none()
                && (self.catalog.is_some() || self.postgres.connected())
                && !self.busy
                && !self.choosing_file
                && !self.sqlite_import_blocks_navigation()
                && self.a11y_picker().is_none()
                && (!self.postgres.connected() || self.document_switch_allowed(cx))
    }

    pub(super) fn toggle_table_designer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_design_table(cx) {
            return;
        }
        if self.table_designer.take().is_some() {
            window.focus(&self.toolbar_focus[ToolbarAction::DesignTable as usize]);
        } else {
            let (dialect, schema) = self.postgres.design_scope().unwrap_or_else(|| (SqlDialect::Sqlite, Some("main".into())));
            let designer = Designer::new(dialect, schema, cx);
            window.focus(&designer.table.focus_handle(cx));
            self.table_designer = Some(designer);
        }
        cx.notify();
    }

    fn table_designer_changed(&mut self, cx: &mut Context<Self>) {
        if let Some(designer) = &mut self.table_designer {
            designer.copied = false;
            cx.notify();
        }
    }

    fn table_designer_action(&mut self, action: DesignAction, window: &mut Window, cx: &mut Context<Self>) {
        let Some(designer) = &mut self.table_designer else { return };
        designer.copied = false;
        match action {
            DesignAction::Copy => {
                if let Ok(ddl) = designer.ddl(cx) {
                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(ddl));
                    designer.copied = true;
                }
            }
            DesignAction::Add if designer.columns.len() < 12 => {
                let column = Column::new(designer.next_id, cx);
                designer.next_id += 1;
                window.focus(&column.name.focus_handle(cx));
                designer.columns.push(column);
            }
            DesignAction::Remove(id) if designer.columns.len() > 1 => {
                designer.columns.retain(|column| column.id != id);
                designer.type_menu = None;
                window.focus(&designer.add);
            }
            DesignAction::Types(id) => {
                designer.type_menu = (designer.type_menu != Some(id)).then_some(id);
                if designer.type_menu.is_some() {
                    window.focus(&designer.types[0]);
                }
            }
            DesignAction::SetType(id, data_type) => {
                if let Some(column) = designer.columns.iter_mut().find(|column| column.id == id) {
                    column.data_type = data_type;
                    designer.type_menu = None;
                    window.focus(&column.buttons[0]);
                }
            }
            DesignAction::Move(id, direction) => {
                if let Some(index) = designer.columns.iter().position(|column| column.id == id)
                    && let Some(destination) = index.checked_add_signed(direction).filter(|&index| index < designer.columns.len())
                {
                    designer.columns.swap(index, destination);
                    window.focus(&designer.columns[destination].name.focus_handle(cx));
                }
            }
            DesignAction::Required(id) | DesignAction::Key(id) | DesignAction::Unique(id) => {
                if let Some(column) = designer.columns.iter_mut().find(|column| column.id == id) {
                    match action {
                        DesignAction::Key(_) => column.primary_key = !column.primary_key,
                        DesignAction::Unique(_) => column.unique = !column.unique,
                        _ if !column.primary_key => column.not_null = !column.not_null,
                        _ => {}
                    }
                }
            }
            _ => {}
        }
        cx.notify();
    }
}
