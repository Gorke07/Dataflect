//! Share database connection settings and author trust and policy locally.

use std::io;

use super::profile_template::{SUFFIX, Template};
use super::profiles::Store;
use super::*;
use crate::workbench::database_glue::export_file::{PublishError, publish_export};

#[derive(Clone)]
struct ImportDraft {
    store: Store,
    template: Template,
    ca: Option<String>,
}

enum ImportFile {
    Template(Store),
    Certificate(Box<ImportDraft>),
}

impl DatabasePage {
    pub(super) fn import_postgres_template(&mut self, store: Store, window: &mut Window, cx: &mut Context<Self>) {
        self.choose_profile_import_file(ImportFile::Template(store), window, cx);
    }

    fn choose_profile_import_file(&mut self, input: ImportFile, window: &mut Window, cx: &mut Context<Self>) {
        self.dismiss_postgres_picker(window, cx);
        let prompt = match input {
            ImportFile::Template(_) => t("Choose a Dataflect connection template…"),
            ImportFile::Certificate(_) => t("Choose a PEM CA certificate…"),
        };
        self.choosing_file = true;
        let reply = cx.prompt_for_paths(gpui::PathPromptOptions { files: true, directories: false, multiple: false, prompt: Some(prompt.into()) });
        cx.spawn_in(window, async move |this, cx| {
            let reply = reply.await;
            this.update_in(cx, |page, window, cx| {
                page.choosing_file = false;
                if !page.document_switch_allowed(cx) {
                    cx.notify();
                    return;
                }
                match (reply, input) {
                    (Ok(Ok(Some(paths))), input) if let Some(path) = paths.first().cloned() => page.read_profile_import_file(input, path, window, cx),
                    (Ok(Ok(None)), ImportFile::Certificate(draft)) => page.review_postgres_template(*draft, window, cx),
                    (Ok(Ok(None)), _) => {}
                    (_, ImportFile::Certificate(draft)) => {
                        page.review_postgres_template(*draft, window, cx);
                        page.postgres.notice = Some(Notice::InvalidCertificate);
                    }
                    _ => page.postgres.notice = Some(Notice::ProfileTemplateInvalid),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn read_profile_import_file(&mut self, input: ImportFile, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let (work, _) = self.postgres.start_work(match input {
            ImportFile::Template(_) => WorkKind::ReadingProfileTemplate,
            ImportFile::Certificate(_) => WorkKind::Certificate,
        });
        let task = cx.background_spawn(async move {
            match input {
                ImportFile::Template(store) => {
                    let template = Template::read(&path).map_err(|_| Notice::ProfileTemplateInvalid)?;
                    Ok((ImportDraft { store, template, ca: None }, true))
                }
                ImportFile::Certificate(mut draft) => match read_ca(&path) {
                    Ok(ca) => {
                        draft.ca = Some(ca);
                        Ok((*draft, true))
                    }
                    Err(_) => Ok((*draft, false)),
                },
            }
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |page, window, cx| {
                if !page.postgres.finish_work(work) || !cx.global::<Settings>().database_enabled {
                    return;
                }
                match result {
                    Ok((draft, false)) => {
                        page.review_postgres_template(draft, window, cx);
                        page.postgres.notice = Some(Notice::InvalidCertificate);
                    }
                    Ok((draft, true)) if draft.ca.is_some() => page.name_imported_postgres_template(draft, window, cx),
                    Ok((draft, true)) => page.review_postgres_template(draft, window, cx),
                    Err(notice) => page.postgres.notice = Some(notice),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn review_postgres_template(&mut self, draft: ImportDraft, window: &mut Window, cx: &mut Context<Self>) {
        let endpoint = &draft.template.endpoint;
        let mut items = vec![pick_item(t("Use system trust store"), None), pick_item(t("Choose a PEM CA certificate…"), None)];
        let extended_security = endpoint.engine.supports_full_workspace();
        if extended_security {
            items.push(pick_item(t("SSH bastion…"), None));
            if endpoint.ssh_bastion().is_some() {
                items.push(pick_item(t("Connect directly"), None));
                items.push(pick_item(t("SSH jump hosts…"), Some(ssh::jumps_label(endpoint))));
            }
        }
        let mut detail = tf(
            "{} · {} · {} · Suggested environment {}",
            &[&draft.template.name, &endpoint.engine.label(), &ssh::address_label(endpoint), &draft.template.environment.label()],
        );
        if let Some(zone) = endpoint.mysql_session_time_zone() {
            detail.push_str(&format!("\n{} UTC{zone}", t("Session time zone")));
        }
        let picker = cx.new(|cx| Picker::new(vec![Source::List { prefix: "", items }], t("Review connection template"), "", None, cx).with_message(detail));
        self.set_postgres_picker(
            picker,
            move |page, _, pick, window, cx| match pick {
                Pick::Item { source: 0, index: 0 } => {
                    let direct_trust = ImportDraft { ca: None, ..draft.clone() };
                    page.name_imported_postgres_template(direct_trust, window, cx);
                }
                Pick::Item { source: 0, index: 1 } => page.choose_profile_import_file(ImportFile::Certificate(Box::new(draft.clone())), window, cx),
                Pick::Item { source: 0, index: 2 } if extended_security => {
                    let draft = draft.clone();
                    page.choose_postgres_ssh(draft.template.endpoint.clone(), window, cx, move |page, endpoint, window, cx| {
                        let mut revised = draft.clone();
                        revised.template.endpoint = endpoint;
                        page.review_postgres_template(revised, window, cx);
                    });
                }
                Pick::Item { source: 0, index: 3 } if extended_security && let Some(endpoint) = draft.template.endpoint.clone().with_ssh_bastion(None) => {
                    let mut revised = draft.clone();
                    revised.template.endpoint = endpoint;
                    page.review_postgres_template(revised, window, cx);
                }
                Pick::Item { source: 0, index: 4 } if extended_security && draft.template.endpoint.ssh_bastion().is_some() => {
                    let draft = draft.clone();
                    page.edit_postgres_ssh_jumps(draft.template.endpoint.clone(), window, cx, move |page, endpoint, window, cx| {
                        let mut revised = draft.clone();
                        revised.template.endpoint = endpoint;
                        page.review_postgres_template(revised, window, cx);
                    });
                }
                _ => {}
            },
            window,
            cx,
        );
    }

    fn name_imported_postgres_template(&mut self, draft: ImportDraft, window: &mut Window, cx: &mut Context<Self>) {
        let source = Source::Input { verb: t("Choose environment"), kind: InputKind::Text };
        let picker = cx.new(|cx| Picker::new(vec![source], t("Name imported connection"), &draft.template.name, None, cx));
        self.set_postgres_picker(
            picker,
            move |page, picker, _, window, cx| {
                let mut named = draft.clone();
                named.template.name = picker.read(cx).query().trim().to_owned();
                page.choose_imported_postgres_environment(named, window, cx);
            },
            window,
            cx,
        );
    }

    fn choose_imported_postgres_environment(&mut self, draft: ImportDraft, window: &mut Window, cx: &mut Context<Self>) {
        let items = Environment::CHOICES.iter().map(|environment| pick_item(environment.label(), None)).collect();
        let picker = cx.new(|cx| {
            Picker::new(vec![Source::List { prefix: "", items }], t("Environment for imported connection"), "", Some(Pick::Item { source: 0, index: 0 }), cx)
                .with_message(t("Choose the local environment. Development and Staging enable reviewed write actions."))
        });
        self.set_postgres_picker(
            picker,
            move |page, _, pick, window, cx| {
                if let Pick::Item { source: 0, index } = pick
                    && let Some(&environment) = Environment::CHOICES.get(index)
                {
                    page.save_imported_postgres_template(draft.clone(), environment, window, cx);
                }
            },
            window,
            cx,
        );
    }

    fn save_imported_postgres_template(&mut self, draft: ImportDraft, environment: Environment, window: &mut Window, cx: &mut Context<Self>) {
        let Ok(profile) = Profile::new(&draft.template.name, draft.template.endpoint.clone(), draft.ca.clone(), environment) else {
            self.name_imported_postgres_template(draft, window, cx);
            self.postgres.notice = Some(Notice::InvalidProfile);
            cx.notify();
            return;
        };
        self.dismiss_postgres_picker(window, cx);
        let (work, _) = self.postgres.start_work(WorkKind::Saving);
        let store = draft.store.clone();
        let task = cx.background_spawn(async move {
            match store.save(&profile) {
                Ok(()) => Notice::ProfileTemplateImported,
                Err(error) if error.downcast_ref::<io::Error>().is_some_and(|error| error.kind() == io::ErrorKind::AlreadyExists) => Notice::ProfileNameExists,
                Err(_) => Notice::ProfileSaveFailed,
            }
        });
        cx.spawn_in(window, async move |this, cx| {
            let notice = task.await;
            this.update_in(cx, |page, window, cx| {
                if !page.postgres.finish_work(work) {
                    return;
                }
                if matches!(notice, Notice::ProfileNameExists) && cx.global::<Settings>().database_enabled {
                    page.name_imported_postgres_template(draft, window, cx);
                }
                page.postgres.notice = Some(notice);
                page.refresh_saved_connection_list(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub(super) fn pick_postgres_template_export(&mut self, store: Store, profiles: Vec<Profile>, window: &mut Window, cx: &mut Context<Self>) {
        let items = profiles.iter().map(|profile| saved::profile_item(profile, &self.postgres.policy)).collect();
        let picker = cx.new(|cx| {
            Picker::new(vec![Source::List { prefix: "", items }], t("Choose connection to export"), "", None, cx)
                .with_message(t("Shares the address, suggested environment and SSH alias. Each recipient chooses TLS trust and enters their own password."))
        });
        self.set_postgres_picker(
            picker,
            move |page, _, pick, window, cx| {
                if let Pick::Item { source: 0, index } = pick
                    && let Some(profile) = profiles.get(index)
                {
                    page.choose_postgres_template_export_path(store.clone(), profile.clone(), window, cx);
                }
            },
            window,
            cx,
        );
    }

    fn choose_postgres_template_export_path(&mut self, store: Store, profile: Profile, window: &mut Window, cx: &mut Context<Self>) {
        self.dismiss_postgres_picker(window, cx);
        self.choosing_file = true;
        let directory = dirs::download_dir().or_else(dirs::home_dir).unwrap_or_else(|| PathBuf::from("."));
        let reply = cx.prompt_for_new_path(&directory, Some(&format!("connection{SUFFIX}")));
        cx.spawn_in(window, async move |this, cx| {
            let reply = reply.await;
            this.update_in(cx, |page, window, cx| {
                page.choosing_file = false;
                if page.document_switch_allowed(cx) {
                    match reply {
                        Ok(Ok(Some(path))) => page.export_postgres_template(store, profile, path, window, cx),
                        Ok(Err(_)) => page.postgres.notice = Some(Notice::ExportFileFailed),
                        _ => {}
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn export_postgres_template(&mut self, store: Store, profile: Profile, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let (work, cancellation) = self.postgres.start_work(WorkKind::ExportingProfileTemplate);
        let task = cx.background_spawn(async move {
            if !store.load().is_ok_and(|profiles| profiles.contains(&profile)) {
                return Notice::ProfilesUnavailable;
            }
            let Ok(mut template) = Template::from_profile(&profile) else { return Notice::ExportFileFailed };
            let policy = policy::Policy::read();
            template.environment = if policy.status() == policy::Status::Unavailable {
                Environment::Unclassified
            } else {
                effective_environment(&policy, &profile.endpoint, profile.environment)
            };
            let Ok(bytes) = template.encode() else { return Notice::ExportFileFailed };
            match publish_export(&path, &cancellation, |writer| writer.write_all(&bytes)) {
                Ok(()) => Notice::Exported(t("Connection template exported.").to_owned()),
                Err(PublishError::Cancelled) => Notice::ExportCancelled,
                Err(PublishError::DestinationExists) => Notice::ExportDestinationExists,
                Err(_) => Notice::ExportFileFailed,
            }
        });
        cx.spawn_in(window, async move |this, cx| {
            let notice = task.await;
            this.update_in(cx, |page, _, cx| {
                if page.postgres.finish_work(work) {
                    page.postgres.notice = Some(notice);
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }
}
