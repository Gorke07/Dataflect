//! Inspect the local records of approved database write attempts.

use super::audit::{Entry, Operation, Outcome};
use super::*;
use crate::workbench::database_glue::export_file::PublishError;

#[derive(Clone, Default)]
struct AuditFilter {
    operation: Option<Operation>,
    outcome: Option<Outcome>,
    environment: Option<Environment>,
}

impl AuditFilter {
    fn matches(&self, entry: &Entry) -> bool {
        self.operation.is_none_or(|value| value == entry.operation)
            && self.outcome.is_none_or(|value| value == entry.outcome)
            && self.environment.is_none_or(|value| value == entry.environment)
    }

    fn summary(&self) -> String {
        [self.operation.map(operation_label), self.outcome.map(outcome_label), self.environment.map(Environment::label)]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" · ")
    }
}

#[derive(Clone)]
struct AuditHistory {
    entries: Arc<[Entry]>,
    filter: AuditFilter,
    query: String,
    delivery_note: Option<&'static str>,
}

impl From<Vec<Entry>> for AuditHistory {
    fn from(entries: Vec<Entry>) -> Self {
        Self { entries: entries.into(), filter: AuditFilter::default(), query: String::new(), delivery_note: None }
    }
}

#[derive(Clone, Copy)]
enum AuditFacet {
    Operation,
    Outcome,
    Environment,
}

impl AuditFacet {
    fn label(self) -> &'static str {
        match self {
            Self::Operation => t("Operation"),
            Self::Outcome => t("Outcome"),
            Self::Environment => t("Environment"),
        }
    }

    fn active(self, filter: &AuditFilter) -> Option<&'static str> {
        match self {
            Self::Operation => filter.operation.map(operation_label),
            Self::Outcome => filter.outcome.map(outcome_label),
            Self::Environment => filter.environment.map(Environment::label),
        }
    }
}

const FACETS: [AuditFacet; 3] = [AuditFacet::Operation, AuditFacet::Outcome, AuditFacet::Environment];
const OPERATIONS: [Operation; 6] = [Operation::RowEdit, Operation::Import, Operation::SqlWrite, Operation::Transfer, Operation::Restore, Operation::Migration];
const OUTCOMES: [Outcome; 7] =
    [Outcome::Started, Outcome::Applied, Outcome::Denied, Outcome::Rejected, Outcome::NotStarted, Outcome::CreatedUnrestored, Outcome::Unknown];

impl DatabasePage {
    pub(super) fn open_database_audit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.dismiss_postgres_picker(window, cx);
        let (work, _) = self.postgres.start_work(WorkKind::ReadingAudit);
        let read = cx.background_spawn(async { (audit_delivery::refresh(), audit::recent()) });
        cx.spawn_in(window, async move |page, cx| {
            let (delivery, entries) = read.await;
            page.update_in(cx, |page, window, cx| {
                if !page.postgres.finish_work(work) || !cx.global::<Settings>().database_enabled {
                    return;
                }
                match entries {
                    Ok(entries) => {
                        let mut history = AuditHistory::from(entries);
                        history.delivery_note = delivery.map(|delivery| match delivery {
                            Ok(()) => t("Central audit delivery is up to date."),
                            Err(_) => t("Central audit delivery is pending or unverified. Open history again to retry."),
                        });
                        page.pick_database_audit(history, None, window, cx);
                    }
                    Err(_) => page.postgres.notice = Some(Notice::AuditUnreadable),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    #[cfg(test)]
    pub(super) fn show_audit_entries_for_test(&mut self, entries: Vec<Entry>, window: &mut Window, cx: &mut Context<Self>) {
        self.pick_database_audit(entries.into(), None, window, cx);
    }

    fn pick_database_audit(&mut self, history: AuditHistory, feedback: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let matching: Vec<_> = history.entries.iter().enumerate().filter_map(|(index, entry)| history.filter.matches(entry).then_some(index)).collect();
        let filter_summary = history.filter.summary();
        let mut items = vec![pick_item(t("Filter audit events…"), (!filter_summary.is_empty()).then_some(filter_summary))];
        if !matching.is_empty() {
            items.push(pick_item(t("Export matching events as JSON Lines…"), None));
        }
        let action_count = items.len();
        items.extend(matching.iter().map(|&index| {
            let entry = &history.entries[index];
            let date = time_label(entry.started_at_ms);
            let endpoint = entry.endpoint_fingerprint.get(..12).unwrap_or(&entry.endpoint_fingerprint);
            pick_item(&entry_label(entry), Some(format!("{date} · {} · {} · {endpoint}", entry.engine.label(), entry.environment.label())))
        }));
        let message = feedback.or_else(|| history.delivery_note.map(str::to_owned)).or_else(|| {
            if history.entries.is_empty() {
                Some(t("No database write attempts recorded.").to_owned())
            } else if matching.is_empty() {
                Some(t("No audit events match these filters.").to_owned())
            } else {
                None
            }
        });
        let picker = cx.new(|cx| {
            let initial = (!matching.is_empty()).then_some(Pick::Item { source: 0, index: action_count });
            let picker = Picker::new(vec![Source::List { prefix: "", items }], t("Database write audit history"), &history.query, initial, cx)
                .with_pinned_items(0, action_count, t("No audit events match these filters."));
            if let Some(message) = message { picker.with_message(message) } else { picker }
        });
        self.set_postgres_picker(
            picker,
            move |page, picker, pick, window, cx| {
                let Pick::Item { source: 0, index } = pick else { return };
                let mut history = history.clone();
                history.query = picker.read(cx).query().to_owned();
                match index {
                    0 => page.pick_audit_filters(history, window, cx),
                    1 if action_count == 2 => {
                        let entries: Vec<_> = picker
                            .read(cx)
                            .visible_items(0)
                            .filter_map(|index| index.checked_sub(action_count).and_then(|index| matching.get(index)))
                            .map(|&index| history.entries[index].clone())
                            .collect();
                        if entries.is_empty() {
                            page.pick_database_audit(history, Some(t("No audit events match these filters.").to_owned()), window, cx);
                        } else {
                            page.choose_audit_export_destination(history, entries, window, cx);
                        }
                    }
                    _ => {
                        if let Some(&entry) = index.checked_sub(action_count).and_then(|index| matching.get(index)) {
                            page.show_database_audit_entry(history.entries[entry].clone(), history, window, cx);
                        }
                    }
                }
            },
            window,
            cx,
        );
    }

    fn pick_audit_filters(&mut self, history: AuditHistory, window: &mut Window, cx: &mut Context<Self>) {
        let mut items: Vec<_> = FACETS.iter().map(|facet| pick_item(facet.label(), facet.active(&history.filter).map(str::to_owned))).collect();
        let clear = if history.filter.summary().is_empty() && history.query.trim().is_empty() {
            None
        } else {
            let index = items.len();
            items.push(pick_item(t("Clear filters"), None));
            Some(index)
        };
        items.push(pick_item(t("Back to audit history"), None));
        let picker = cx.new(|cx| Picker::new(vec![Source::List { prefix: "", items }], t("Filter audit events"), "", None, cx));
        self.set_postgres_picker(
            picker,
            move |page, _, pick, window, cx| {
                let Pick::Item { source: 0, index } = pick else { return };
                let mut history = history.clone();
                if let Some(&facet) = FACETS.get(index) {
                    page.pick_audit_filter_values(history, facet, window, cx);
                } else {
                    if clear == Some(index) {
                        history.filter = AuditFilter::default();
                        history.query.clear();
                    }
                    page.pick_database_audit(history, None, window, cx);
                }
            },
            window,
            cx,
        );
    }

    fn pick_audit_filter_values(&mut self, history: AuditHistory, facet: AuditFacet, window: &mut Window, cx: &mut Context<Self>) {
        let (title, all, labels) = match facet {
            AuditFacet::Operation => (t("Filter by operation"), t("All operations"), OPERATIONS.map(operation_label).to_vec()),
            AuditFacet::Outcome => (t("Filter by outcome"), t("All outcomes"), OUTCOMES.map(outcome_label).to_vec()),
            AuditFacet::Environment => (t("Filter by environment"), t("All environments"), Environment::CHOICES.map(Environment::label).to_vec()),
        };
        let selected = match facet {
            AuditFacet::Operation => OPERATIONS.iter().position(|choice| Some(*choice) == history.filter.operation),
            AuditFacet::Outcome => OUTCOMES.iter().position(|choice| Some(*choice) == history.filter.outcome),
            AuditFacet::Environment => Environment::CHOICES.iter().position(|choice| Some(*choice) == history.filter.environment),
        }
        .map_or(0, |index| index + 1);
        let mut items: Vec<_> = std::iter::once(all).chain(labels).map(|label| pick_item(label, None)).collect();
        let back = items.len();
        items.push(pick_item(t("Back to audit filters"), None));
        let picker = cx.new(|cx| Picker::new(vec![Source::List { prefix: "", items }], title, "", Some(Pick::Item { source: 0, index: selected }), cx));
        self.set_postgres_picker(
            picker,
            move |page, _, pick, window, cx| {
                let Pick::Item { source: 0, index } = pick else { return };
                let mut history = history.clone();
                if index == back {
                    page.pick_audit_filters(history, window, cx);
                    return;
                }
                let choice = index.checked_sub(1);
                match facet {
                    AuditFacet::Operation => history.filter.operation = choice.and_then(|index| OPERATIONS.get(index)).copied(),
                    AuditFacet::Outcome => history.filter.outcome = choice.and_then(|index| OUTCOMES.get(index)).copied(),
                    AuditFacet::Environment => history.filter.environment = choice.and_then(|index| Environment::CHOICES.get(index)).copied(),
                }
                page.pick_database_audit(history, None, window, cx);
            },
            window,
            cx,
        );
    }

    fn choose_audit_export_destination(&mut self, history: AuditHistory, entries: Vec<Entry>, window: &mut Window, cx: &mut Context<Self>) {
        self.dismiss_postgres_picker(window, cx);
        self.choosing_file = true;
        let directory = dirs::download_dir().or_else(dirs::home_dir).unwrap_or_else(|| PathBuf::from("."));
        let reply = cx.prompt_for_new_path(&directory, Some("database-write-audit.jsonl"));
        cx.spawn_in(window, async move |this, cx| {
            let reply = reply.await;
            this.update_in(cx, |page, window, cx| {
                page.choosing_file = false;
                if page.document_switch_allowed(cx) {
                    match reply {
                        Ok(Ok(Some(mut path))) => {
                            if path.extension().is_none() {
                                path.set_extension("jsonl");
                            }
                            page.export_audit_snapshot(history, entries, path, window, cx);
                        }
                        Ok(Err(_)) => page.show_audit_export_result(history, Notice::ExportFileFailed, window, cx),
                        _ => page.pick_database_audit(history, None, window, cx),
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn export_audit_snapshot(&mut self, history: AuditHistory, entries: Vec<Entry>, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let (work, _) = self.postgres.start_work(WorkKind::ExportingAudit);
        let task = cx.background_spawn(async move {
            match audit::export_entries(&path, &entries) {
                Ok(()) => Notice::Exported(tn("Exported {} audit event.", "Exported {} audit events.", entries.len(), &[])),
                Err(PublishError::DestinationExists) => Notice::ExportDestinationExists,
                Err(_) => Notice::ExportFileFailed,
            }
        });
        cx.spawn_in(window, async move |this, cx| {
            let notice = task.await;
            this.update_in(cx, |page, window, cx| {
                if page.postgres.finish_work(work) && page.document_switch_allowed(cx) {
                    page.show_audit_export_result(history, notice, window, cx);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn show_audit_export_result(&mut self, history: AuditHistory, result: Notice, window: &mut Window, cx: &mut Context<Self>) {
        let message = result.label().to_owned();
        self.postgres.notice = Some(result);
        self.pick_database_audit(history, Some(message), window, cx);
    }

    fn show_database_audit_entry(&mut self, entry: Entry, history: AuditHistory, window: &mut Window, cx: &mut Context<Self>) {
        let scope = tf("{} · {} · Endpoint {}", &[&entry.engine.label(), &entry.environment.label(), &entry.endpoint_fingerprint]);
        let operation = tf("Operation ID {}", &[&entry.id]);
        let started = tf("Started {}", &[&time_label(entry.started_at_ms)]);
        let mut lines = vec![entry_label(&entry), scope, operation, started];
        if let Some(finished) = entry.finished_at_ms {
            lines.push(tf("Finished {}", &[&time_label(finished)]));
        }
        let details = lines.join("\n");
        let items = vec![pick_item(t("Copy audit entry"), None), pick_item(t("Back to audit history"), None)];
        let picker = cx.new(|cx| Picker::new(vec![Source::List { prefix: "", items }], t("Database audit entry"), "", None, cx).with_message(details));
        self.set_postgres_picker(
            picker,
            move |page, _, pick, window, cx| match pick {
                Pick::Item { source: 0, index: 0 } => match serde_json::to_string_pretty(&entry) {
                    Ok(json) => {
                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(json));
                        page.postgres.notice = Some(Notice::StructureCopied);
                        cx.notify();
                    }
                    Err(_) => {
                        page.postgres.notice = Some(Notice::AuditUnreadable);
                        cx.notify();
                    }
                },
                Pick::Item { source: 0, index: 1 } => page.pick_database_audit(history.clone(), None, window, cx),
                _ => {}
            },
            window,
            cx,
        );
    }
}

fn entry_label(entry: &Entry) -> String {
    format!("{} · {}", operation_label(entry.operation), outcome_label(entry.outcome))
}

fn operation_label(operation: Operation) -> &'static str {
    match operation {
        Operation::RowEdit => t("Row edit"),
        Operation::Import => t("Data import"),
        Operation::SqlWrite => t("SQL write"),
        Operation::Transfer => t("Row transfer"),
        Operation::Restore => t("Database restore"),
        Operation::Migration => t("Schema migration"),
    }
}

fn outcome_label(outcome: Outcome) -> &'static str {
    match outcome {
        Outcome::Started => t("Unfinished"),
        Outcome::Applied => t("Applied"),
        Outcome::Denied => t("Denied by policy"),
        Outcome::Rejected => t("Rejected"),
        Outcome::NotStarted => t("Not started"),
        Outcome::CreatedUnrestored => t("Database created, restore incomplete"),
        Outcome::Unknown => t("Commit unconfirmed"),
    }
}

fn time_label(milliseconds: u64) -> String {
    let date = crate::compare_logic::utc_text(i64::try_from(milliseconds).unwrap_or(i64::MAX));
    format!("{date} UTC")
}
