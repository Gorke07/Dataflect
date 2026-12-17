//! Collect fresh values for a full export of a completed SQL query.

use super::sql_parameters::{Action, Form, Scope, Values};
use super::*;

type Continue = dyn FnOnce(&mut DatabasePage, Values, &mut Window, &mut Context<DatabasePage>);

pub(super) struct Prompt {
    form: Form,
    return_focus: FocusHandle,
    next: Box<Continue>,
}

impl Prompt {
    pub(super) fn render(&self, p: &Palette, cx: &mut Context<DatabasePage>) -> impl IntoElement {
        let owner = self.form.owner();
        div().flex_1().min_h_0().min_w_0().child(self.form.render(t("Continue to export…"), p, cx, move |action, page, window, cx| {
            page.export_parameter_action(owner, action, window, cx);
        }))
    }
}

impl DatabasePage {
    pub(super) fn prompt_export_parameters(
        &mut self,
        names: Vec<String>,
        return_focus: FocusHandle,
        next: impl FnOnce(&mut Self, Values, &mut Window, &mut Context<Self>) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(form) = Form::new(Scope::Export, names, cx) else { return };
        window.focus(&form.focus_handle(cx));
        self.export_parameters = Some(Prompt { form, return_focus, next: Box::new(next) });
        cx.notify();
    }

    fn export_parameter_action(&mut self, owner: gpui::EntityId, action: Action, window: &mut Window, cx: &mut Context<Self>) {
        if !cx.global::<Settings>().database_enabled || self.busy || self.choosing_file {
            return;
        }
        let Some(prompt) = self.export_parameters.as_mut().filter(|prompt| prompt.form.owner() == owner) else { return };
        match action {
            Action::ToggleNull(index) => prompt.form.toggle_null(index),
            Action::Cancel => {
                window.focus(&prompt.return_focus);
                self.export_parameters = None;
            }
            Action::Run => {
                let Some(values) = prompt.form.values(cx) else { return };
                let prompt = self.export_parameters.take().expect("active export parameter form");
                window.focus(&prompt.return_focus);
                (prompt.next)(self, values, window, cx);
            }
        }
        cx.notify();
    }
}
