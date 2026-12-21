//! Connect the shared import form to the server workflow.

use super::super::super::import_ui::{self, Action, Panel, Sample, Stage};
use super::*;

impl DatabasePage {
    pub(in crate::workbench::database_glue::postgres) fn render_postgres_import(&self, flow: &Flow, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let destination = flow.target.relation_label();
        let context = format!("{} · {}", display_text(&flow.target.profile.name), flow.target.profile.environment.label());
        let phase = match &flow.phase {
            Phase::Mapping => Stage::Mapping,
            Phase::Reviewed(review) => Stage::Reviewed(Sample { rows: review.rows(), preview: &review.preview }),
            Phase::Applying => Stage::Applying,
            Phase::Unknown => Stage::Unknown,
        };
        import_ui::render(
            Panel {
                prefix: "postgres",
                id: flow.id,
                form: &flow.form,
                phase,
                source_label: match flow.file.file_format() {
                    Some(database::ExportFormat::Csv) => t("CSV file"),
                    None => t("Source SQLite table"),
                    Some(database::ExportFormat::JsonLines) => t("JSON Lines file"),
                },
                source_types: flow.source_types.as_ref(),
                already_matches: matches!(&flow.phase, Phase::Reviewed(review) if review.already_matches()),
                filename: flow.file.name(),
                destination: &destination,
                context: &context,
                available: self.import_available(cx),
                write_allowed: self.postgres.policy.allows_sql_write(&flow.target.profile.endpoint, flow.target.profile.environment),
            },
            Self::import_action,
            p,
            cx,
        )
        .into_any_element()
    }

    fn import_action(&mut self, id: u64, action: Action, window: &mut Window, cx: &mut Context<Self>) {
        if !self.import_available(cx) || self.postgres.import.as_ref().is_none_or(|flow| flow.id != id) {
            return;
        }
        match action {
            Action::Close => {
                let unknown = self.postgres.import.as_ref().is_some_and(Flow::outcome_unknown);
                self.postgres.import = None;
                if !unknown {
                    self.postgres.notice = None;
                }
                window.focus(&self.toolbar_focus[ToolbarAction::ExportRemote as usize]);
                cx.notify();
            }
            Action::Back => {
                if let Some(flow) = self.postgres.import.as_mut().filter(|flow| matches!(flow.phase, Phase::Reviewed(_))) {
                    flow.phase = Phase::Mapping;
                    flow.form.scroll = ScrollHandle::new();
                    self.postgres.notice = None;
                    window.focus(&flow.form.scroll_focus);
                    cx.notify();
                }
            }
            Action::Map(index) => self.edit_import_mapping(id, index, window, cx),
            Action::Review => self.review_postgres_import(id, window, cx),
            Action::Apply => self.confirm_postgres_import(id, window, cx),
        }
    }
}
