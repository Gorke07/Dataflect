//! Show the exact scope, selected keys and outcome of a table data transfer.

use super::*;
use driver::DataTransferIssue;

#[derive(Clone, Copy)]
enum Button {
    Select(usize),
    Review,
    Back,
    Apply,
    CompareAgain,
    Acknowledge,
    KeepPending,
    ClearPending,
    Job(job_view::Action, bool),
}

impl Outcome {
    pub(in super::super) fn message(&self, engine: Option<Engine>) -> String {
        match self {
            Self::Applied { inserted, updated, deleted: 0 } => tf("Transfer complete · {} inserted · {} updated", &[inserted, updated]),
            Self::Applied { inserted, updated, deleted } => tf("Transfer complete · {} inserted · {} updated · {} deleted", &[inserted, updated, deleted]),
            Self::ProfileChanged => t("A saved connection changed before the transfer. Compare the tables again.").to_owned(),
            Self::NotStarted(error) => tf("Transfer could not start · {}", &[error]),
            Self::Conflict => t("A selected row no longer matches the review or conflicts with the target. The transfer was rolled back.").to_owned(),
            Self::Unknown => t("The target did not confirm the commit. Compare the tables again to check their current data.").to_owned(),
            Self::Pending(_) => t("The previous transfer still needs verification. Compare again to check the target.").to_owned(),
            Self::Rejected(issue) => match issue {
                // SQL Server copies stored values exactly, so it names the rules a table must meet.
                DataTransferIssue::UnsupportedTarget if engine == Some(Engine::SqlServer) => t(
                    "SQL Server cannot transfer rows into this table. It needs a primary key and no triggers, foreign keys, check constraints, rowversion or computed columns, and the selected rows must not change a key or identity column.",
                ),
                DataTransferIssue::UnsupportedTarget => t("The target table does not support transactional row transfer."),
                DataTransferIssue::DeleteDependencies if engine == Some(Engine::Mysql) => {
                    t("The target table has an incoming foreign key. Selected rows were not deleted.")
                }
                DataTransferIssue::DeleteDependencies => t("A foreign key can change other rows when a selected target row is deleted."),
                DataTransferIssue::DeleteVerification => t("Dataflect could not verify safe deletion. Check the target table name and PROCESS privilege."),
                DataTransferIssue::SourceUnavailable => t("The source table could not be read for transfer."),
                DataTransferIssue::TargetUnavailable if engine == Some(Engine::SqlServer) => t(
                    "The target table could not be written. Check that the login may insert, update and delete its rows, holds VIEW DEFINITION in the database and SELECT on sys.sql_expression_dependencies, holds ALTER on a table with an identity column, and that the table is not locked.",
                ),
                DataTransferIssue::TargetUnavailable => t("The target table could not be written. Check its permissions."),
                DataTransferIssue::Incompatible if engine == Some(Engine::SqlServer) => t(
                    "The table structure changed, or a column differs between the tables. SQL Server transfers need the same column names with the same declared types, lengths, precision, scale and collations.",
                ),
                DataTransferIssue::Incompatible => t("The table structure changed or is incompatible with this transfer."),
                DataTransferIssue::Limit => t("The transfer exceeds the supported data limits."),
                _ => t("The transfer was rejected before commit."),
            }
            .to_owned(),
        }
    }
}

impl DatabasePage {
    pub(in super::super) fn data_transfer_selection(
        &self,
        report: &Report,
        transfer: &Transfer,
        compact: bool,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(6.))
            .when_some(report.selected.filter(|&index| report.comparison.differences[index].can_transfer()), |bar, index| {
                bar.child(self.data_transfer_button(report, transfer, Button::Select(index), p, cx))
            })
            .when(!compact, |bar| bar.child(self.data_transfer_review_button(report, transfer, p, cx)))
            .when(job_view::available(&report.comparison), |bar| {
                bar.child(self.data_transfer_button(report, transfer, Button::Job(job_view::Action::Review, true), p, cx))
            })
            .when(report.comparison.job_candidates().is_some_and(|rows| rows.truncated), |bar| {
                bar.child(div().text_color(c(p.text_muted)).child(t("Transfer jobs support up to 50,000 compared rows.")))
            })
            .when(transfer.selected.len() == MAX_DATA_TRANSFER_ROWS, |bar| {
                bar.child(div().text_color(c(p.text_muted)).child(tf("Select up to {} rows per transfer.", &[&MAX_DATA_TRANSFER_ROWS])))
            })
    }

    pub(in super::super) fn data_transfer_review_button(
        &self,
        report: &Report,
        transfer: &Transfer,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        self.data_transfer_button(report, transfer, Button::Review, p, cx)
    }

    pub(in super::super) fn render_data_transfer(&self, report: &Report, transfer: &Transfer, p: &Palette, cx: &mut Context<Self>) -> gpui::AnyElement {
        if let Stage::Job(state) = &transfer.stage {
            return self.render_transfer_job(report, transfer, state, p, cx).into_any_element();
        }
        let id = report.id;
        let target_engine = transfer.pair.as_ref().map(|pair| pair.target.profile.endpoint.engine);
        let title = match transfer.stage {
            Stage::Review { .. } | Stage::Preparing => t("Review row transfer"),
            Stage::Applying => t("Transferring selected rows…"),
            Stage::Finished(Outcome::Pending(_)) => t("Pending row transfer"),
            Stage::Finished(_) => t("Row transfer"),
            Stage::Selecting | Stage::Job(_) => unreachable!("handled in separate view"),
        };
        let body = match &transfer.stage {
            Stage::Review { plan, review } => transfer_review(report, transfer, plan, review, target_engine, p).into_any_element(),
            Stage::Preparing => div().track_focus(&transfer.focus[2]).into_any_element(),
            Stage::Applying => div()
                .id("postgres-data-transfer-progress")
                .track_focus(&transfer.focus[2])
                .p(px(10.))
                .child(t("Checking the selected rows and applying changes in one transaction."))
                .into_any_element(),
            Stage::Finished(outcome) => {
                let message = if transfer.acknowledging {
                    t("Clear this recovery record after reviewing the target. The next transfer requires a fresh comparison and approval.").to_owned()
                } else {
                    outcome.message(target_engine)
                };
                div()
                    .id("postgres-data-transfer-result")
                    .debug_selector(|| "postgres-data-transfer-result".into())
                    .relative()
                    .p(px(10.))
                    .whitespace_normal()
                    .child(control(Control::text(t("Database Manager"), "postgres-data-transfer-result", accesskit::Role::Status, message.clone())))
                    .child(message)
                    .into_any_element()
            }
            Stage::Selecting | Stage::Job(_) => unreachable!("handled in separate view"),
        };
        let actions = div().flex().flex_wrap().gap(px(6.)).when(transfer.reviewing(), |actions| {
            actions.child(self.data_transfer_button(report, transfer, Button::Back, p, cx)).child(self.data_transfer_button(
                report,
                transfer,
                Button::Apply,
                p,
                cx,
            ))
        });
        let actions = actions
            .when(matches!(transfer.stage, Stage::Finished(_)) && !transfer.acknowledging, |actions| {
                actions.child(self.data_report_button(report, view::Action::Close, p, cx)).child(self.data_transfer_button(
                    report,
                    transfer,
                    Button::CompareAgain,
                    p,
                    cx,
                ))
            })
            .when(matches!(transfer.stage, Stage::Finished(Outcome::Pending(_))) && !transfer.acknowledging, |actions| {
                actions.child(self.data_transfer_button(report, transfer, Button::Acknowledge, p, cx))
            })
            .when(transfer.acknowledging, |actions| {
                actions.child(self.data_transfer_button(report, transfer, Button::KeepPending, p, cx)).child(self.data_transfer_button(
                    report,
                    transfer,
                    Button::ClearPending,
                    p,
                    cx,
                ))
            });

        div()
            .id("postgres-data-transfer")
            .debug_selector(|| "postgres-data-transfer".into())
            .relative()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .on_key_down(cx.listener(move |page, event: &gpui::KeyDownEvent, window, cx| {
                if event.keystroke.key != "escape" {
                    return;
                }
                let Some(transfer) = page.postgres.data_report.as_ref().filter(|report| report.id == id).and_then(|report| report.transfer.as_ref()) else {
                    return;
                };
                if transfer.applying() {
                    return;
                }
                cx.stop_propagation();
                if transfer.acknowledging {
                    page.activate_data_transfer(id, Action::KeepPending, window, cx);
                } else if transfer.reviewing() {
                    page.activate_data_transfer(id, Action::Back, window, cx);
                } else {
                    page.activate_data_comparison(id, view::Action::Close, window, cx);
                }
            }))
            .child(control(Control::new(t("Database Manager"), "postgres-data-transfer", accesskit::Role::Group, title)))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .justify_between()
                    .items_center()
                    .gap(px(6.))
                    .px(px(10.))
                    .py(px(5.))
                    .border_b_1()
                    .border_color(c(p.border))
                    .child(div().font_weight(gpui::FontWeight::SEMIBOLD).child(title))
                    .child(actions),
            )
            .child(div().p(px(10.)).child(structure_ui::comparison_endpoints(&report.source, &report.target, p)))
            .when_some(transfer.managed_target_environment(&self.postgres.policy), |panel, environment| {
                panel.child(div().px(px(10.)).text_color(c(p.text_muted)).child(tf("Managed target environment · {}", &[&environment.label()])))
            })
            .when(transfer.reviewing() && !transfer.write_allowed(&self.postgres.policy), |panel| {
                panel.child(div().px(px(10.)).text_color(c(p.text_muted)).child(t("Managed database policy blocks writes for this environment.")))
            })
            .child(body)
            .into_any_element()
    }

    fn render_transfer_job(
        &self,
        report: &Report,
        transfer: &Transfer,
        state: &job_view::State,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        use job_view::{Action as JobAction, State};

        let copy = job_view::copy(state, transfer.acknowledging);
        let allowed = transfer.write_allowed(&self.postgres.policy);
        let busy = self.postgres.running();
        let id = report.id;
        let mut actions = div().flex().flex_wrap().gap(px(6.));
        let mut button = |action, enabled| self.data_transfer_button(report, transfer, Button::Job(action, enabled), p, cx);
        match state {
            State::Review(_) => {
                actions = actions.child(button(JobAction::Back, true)).child(button(JobAction::Start, allowed));
            }
            State::Saved(_) if transfer.acknowledging => {
                actions = actions.child(button(JobAction::Keep, !busy)).child(button(JobAction::ConfirmDiscard, !busy));
            }
            State::Saved(saved) => {
                actions = actions.child(button(JobAction::Refresh, !busy)).child(button(JobAction::Discard, !busy));
                if saved.ready.is_some() {
                    actions = actions.child(button(JobAction::Continue, allowed && !busy));
                }
                actions = actions.child(self.data_report_button(report, view::Action::Close, p, cx));
            }
            State::Running(run) => {
                actions = actions.child(button(JobAction::Pause, !run.progress.pause.load(std::sync::atomic::Ordering::Acquire)));
            }
            State::Stopped(_, _) => {
                actions = actions.child(button(JobAction::Refresh, !busy)).child(self.data_report_button(report, view::Action::Close, p, cx));
            }
        }
        let endpoints = if matches!(state, State::Saved(saved) if !saved.same_pair) {
            div().text_color(c(p.text_muted)).child(tf("Target table · {}", &[&report.target])).into_any_element()
        } else {
            structure_ui::comparison_endpoints(&report.source, &report.target, p).into_any_element()
        };
        let inserts = tn("{} insert", "{} inserts", copy.inserted, &[]);
        let updates = tn("{} update", "{} updates", copy.updated, &[]);
        let progress = tf("{} of {} groups confirmed · {} · {}", &[&copy.completed, &copy.groups, &inserts, &updates]);
        div()
            .id("postgres-data-job")
            .debug_selector(|| "postgres-data-job".into())
            .relative()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .on_key_down(cx.listener(move |page, event: &gpui::KeyDownEvent, window, cx| {
                if event.keystroke.key != "escape" {
                    return;
                }
                let Some(transfer) = page.postgres.data_report.as_ref().filter(|report| report.id == id).and_then(|report| report.transfer.as_ref()) else {
                    return;
                };
                if transfer.applying() {
                    return;
                }
                cx.stop_propagation();
                if transfer.acknowledging {
                    page.activate_data_transfer(id, Action::Job(JobAction::Keep), window, cx);
                } else if matches!(&transfer.stage, Stage::Job(state) if matches!(state.as_ref(), State::Review(_))) {
                    page.activate_data_transfer(id, Action::Job(JobAction::Back), window, cx);
                } else {
                    page.activate_data_comparison(id, view::Action::Close, window, cx);
                }
            }))
            .child(control(Control::new(t("Database Manager"), "postgres-data-job", accesskit::Role::Group, copy.title)))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .justify_between()
                    .items_center()
                    .gap(px(6.))
                    .px(px(10.))
                    .py(px(5.))
                    .border_b_1()
                    .border_color(c(p.border))
                    .child(div().font_weight(gpui::FontWeight::SEMIBOLD).child(copy.title))
                    .child(actions),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .p(px(10.))
                    .child(endpoints)
                    .child(
                        div()
                            .text_color(c(p.text_muted))
                            .child(control(Control::text(t("Database Manager"), "postgres-data-job-progress", accesskit::Role::Label, &progress)))
                            .child(progress),
                    )
                    .child(
                        div()
                            .id("postgres-data-job-status")
                            .debug_selector(|| "postgres-data-job-status".into())
                            .whitespace_normal()
                            .child(control(Control::text(t("Database Manager"), "postgres-data-job-status", accesskit::Role::Status, copy.message.clone())))
                            .child(copy.message),
                    )
                    .when(!allowed && (matches!(state, State::Review(_)) || matches!(state, State::Saved(saved) if saved.ready.is_some())), |panel| {
                        panel.child(div().text_color(c(p.text_muted)).child(t("Managed database policy blocks writes for this environment.")))
                    }),
            )
    }

    fn data_transfer_button(&self, report: &Report, transfer: &Transfer, button: Button, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let (id, label, action, tab, enabled) = match button {
            Button::Select(index) => {
                let selected = transfer.selected.contains(&index);
                let deleting = report.comparison.differences[index].kind == DifferenceKind::TargetOnly;
                let label = match (deleting, selected) {
                    (true, true) => t("Keep target row"),
                    (true, false) => t("Select target row to delete"),
                    (false, true) => t("Remove row from transfer"),
                    (false, false) => t("Select row for transfer"),
                };
                ("postgres-data-transfer-select", label.to_owned(), Action::Toggle(index), 0, selected || transfer.selected.len() < MAX_DATA_TRANSFER_ROWS)
            }
            Button::Review => (
                "postgres-data-transfer-review",
                tn("Review {} selected row", "Review {} selected rows", transfer.selected.len(), &[]),
                Action::Review,
                1,
                !transfer.selected.is_empty(),
            ),
            Button::Back => ("postgres-data-transfer-back", t("Back to selection").to_owned(), Action::Back, 2, true),
            Button::Apply => {
                let label = match &transfer.stage {
                    Stage::Review { plan, .. } if plan.deleted() != 0 => {
                        tn("Apply and delete {} target row", "Apply and delete {} target rows", plan.deleted(), &[])
                    }
                    _ => t("Apply selected rows").to_owned(),
                };
                ("postgres-data-transfer-apply", label, Action::Apply, 3, transfer.write_allowed(&self.postgres.policy))
            }
            Button::CompareAgain => {
                ("postgres-data-transfer-refresh", t("Compare again").to_owned(), Action::CompareAgain, 2, transfer.pair.is_some() && !self.postgres.running())
            }
            Button::Acknowledge => {
                ("postgres-data-transfer-acknowledge", t("Review recovery record").to_owned(), Action::Acknowledge, 3, !self.postgres.running())
            }
            Button::KeepPending => ("postgres-data-transfer-keep-pending", t("Keep recovery record").to_owned(), Action::KeepPending, 2, true),
            Button::ClearPending => ("postgres-data-transfer-clear-pending", t("Clear recovery record").to_owned(), Action::ClearPending, 3, true),
            Button::Job(action, enabled) => {
                use job_view::Action as JobAction;
                let (id, label, tab) = match action {
                    JobAction::Review => ("postgres-data-job-review", t("Review transfer job"), 4),
                    JobAction::Back => ("postgres-data-job-back", t("Back to differences"), 2),
                    JobAction::Start => ("postgres-data-job-start", t("Start transfer job"), 3),
                    JobAction::Continue => ("postgres-data-job-continue", t("Continue transfer"), 3),
                    JobAction::Pause => ("postgres-data-job-pause", t("Pause after current group"), 2),
                    JobAction::Refresh => ("postgres-data-job-refresh", t("Compare again"), 2),
                    JobAction::Discard => ("postgres-data-job-discard", t("Review job removal"), 4),
                    JobAction::Keep => ("postgres-data-job-keep", t("Keep transfer job"), 2),
                    JobAction::ConfirmDiscard => ("postgres-data-job-confirm-discard", t("Discard transfer job"), 4),
                };
                (id, label.to_owned(), Action::Job(action), tab, enabled)
            }
        };
        let focus = &transfer.focus[tab];
        let report_id = report.id;
        let activate = move |page: &mut Self, window: &mut Window, cx: &mut Context<Self>| page.activate_data_transfer(report_id, action, window, cx);
        let mut semantic = Control::new(t("Database Manager"), id, accesskit::Role::Button, label.clone()).focus(focus.clone());
        semantic.disabled = !enabled;
        if enabled {
            semantic = semantic.on_entity(cx.entity().downgrade(), activate);
        }

        div()
            .id(id)
            .debug_selector(move || id.into())
            .relative()
            .track_focus(&focus.clone().tab_stop(enabled))
            .h(px(26.))
            .px(px(8.))
            .flex()
            .items_center()
            .border_1()
            .border_color(c(p.border))
            .rounded(px(theme::radius::SM))
            .text_color(c(if enabled { p.text } else { p.text_muted }))
            .focus(|item| item.border_color(c(p.accent)))
            .when(matches!(button, Button::Apply | Button::Job(job_view::Action::Start | job_view::Action::Continue, _)), |item| {
                item.font_weight(gpui::FontWeight::SEMIBOLD)
            })
            .child(control(semantic))
            .child(label)
            .when(enabled, |item| {
                item.cursor_pointer()
                    .hover(|item| item.bg(c(p.surface_hover)))
                    .on_click(cx.listener(move |page, event: &gpui::ClickEvent, window, cx| {
                        if !event.is_keyboard() {
                            activate(page, window, cx);
                        }
                    }))
                    .on_key_down(cx.listener(move |page, event: &gpui::KeyDownEvent, window, cx| {
                        if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                            cx.stop_propagation();
                            activate(page, window, cx);
                        }
                    }))
            })
    }
}

fn transfer_review(
    report: &Report,
    transfer: &Transfer,
    plan: &DataTransferPlan,
    review: &DataTransferReview,
    target_engine: Option<Engine>,
    p: &Palette,
) -> gpui::Div {
    let statements = &review.statements;
    let scroll = transfer.scroll.clone();
    let deleted = plan.deleted();
    let inserts = tn("{} insert", "{} inserts", plan.inserted(), &[]);
    let updates = tn("{} update", "{} updates", plan.updated(), &[]);
    let deletes = tn("{} delete", "{} deletes", deleted, &[]);
    let counts = format!("{inserts} · {updates} · {deletes}");
    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .min_w_0()
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(5.))
                .px(px(10.))
                .pb(px(8.))
                .child(
                    div()
                        .relative()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .child(control(Control::text(t("Database Manager"), "postgres-transfer-counts", accesskit::Role::Status, &counts)))
                        .child(counts),
                )
                .child(div().text_color(c(p.text_muted)).child(t("The target is updated only if all selected rows still match this comparison.")))
                // SQL Server advances an identity counter to an explicitly inserted value, and a rolled-back insert
                // does not move it back, so the user learns it before applying.
                .when(review.identity_insert, |summary| {
                    let notice = t("The target table's identity counter may advance to the inserted keys, even if the transfer is rolled back.");
                    summary.child(
                        div()
                            .relative()
                            .text_color(c(p.text_muted))
                            .child(control(Control::text(t("Database Manager"), "postgres-transfer-identity", accesskit::Role::Status, notice)))
                            .child(notice),
                    )
                })
                .when(deleted != 0, |summary| {
                    summary
                        .child(
                            div()
                                .text_color(c(p.danger))
                                .child(t("Deleted rows are removed from the target. Dataflect rechecks that their keys are absent from the source.")),
                        )
                        .when(target_engine == Some(Engine::Mysql), |summary| {
                            summary.child(
                                div().text_color(c(p.text_muted)).child(t("Oracle MySQL requires PROCESS and a target table with no incoming foreign keys.")),
                            )
                        })
                }),
        )
        .child(
            div()
                .id("postgres-data-transfer-review-rows")
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .track_focus(&transfer.focus[4].clone().tab_stop(true))
                .border_1()
                .border_color(c(p.border))
                .focus(|rows| rows.border_color(c(p.accent)))
                .track_scroll(&transfer.scroll)
                .overflow_y_scroll()
                .on_key_down(move |event: &gpui::KeyDownEvent, window, cx| view::scroll_data_report(&scroll, event, window, cx))
                .children(transfer.selected.iter().zip(statements).map(|(&index, statement)| {
                    let row = &report.comparison.differences[index];
                    let operation = match row.kind {
                        DifferenceKind::SourceOnly => t("Insert"),
                        DifferenceKind::Changed => t("Update"),
                        DifferenceKind::TargetOnly => t("Delete from target"),
                    };
                    let key = report
                        .comparison
                        .key_columns
                        .iter()
                        .zip(&row.key)
                        .map(|(name, value)| format!("{} = {}", display_text(name), view::cell_label(Some(value))))
                        .collect::<Vec<_>>()
                        .join(" · ");
                    let label = format!("{operation} · {key}");
                    let statement = display_text(statement);
                    div()
                        .relative()
                        .flex()
                        .flex_none()
                        .flex_col()
                        .min_w_0()
                        .gap(px(4.))
                        .px(px(10.))
                        .py(px(5.))
                        .border_t_1()
                        .border_color(c(p.border))
                        .child(control(Control::text(
                            t("Database Manager"),
                            format!("postgres-data-transfer-reviewed-row-{index}"),
                            accesskit::Role::ListItem,
                            label,
                        )))
                        .child(
                            div()
                                .flex()
                                .gap(px(8.))
                                .child(
                                    div()
                                        .flex_none()
                                        .text_color(c(if row.kind == DifferenceKind::TargetOnly { p.danger } else { p.text_muted }))
                                        .child(operation),
                                )
                                .child(div().flex_1().min_w_0().font_family(ui::MONO_FONT).whitespace_normal().child(key)),
                        )
                        .child(
                            div()
                                .relative()
                                .min_w_0()
                                .p(px(5.))
                                .bg(c(p.surface))
                                .font_family(ui::MONO_FONT)
                                .whitespace_normal()
                                .child(control(
                                    Control::new(
                                        t("Database Manager"),
                                        format!("postgres-data-transfer-sql-{index}"),
                                        accesskit::Role::Document,
                                        t("Reviewed SQL"),
                                    )
                                    .value(statement.clone()),
                                ))
                                .child(statement),
                        )
                })),
        )
}
