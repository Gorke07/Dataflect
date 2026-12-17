//! Replace the trust source of a saved direct database connection.

use super::*;
use profiles::Store;

impl DatabasePage {
    pub(super) fn can_edit_disconnected_saved_connection(&self, cx: &App) -> bool {
        !self.busy
            && !self.choosing_file
            && !self.postgres.connected()
            && !self.postgres.running()
            && !self.postgres.navigation_blocked()
            && cx.global::<Settings>().database_enabled
    }

    pub(super) fn pick_saved_tls_profile(&mut self, store: Store, profiles: &[Profile], window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_edit_disconnected_saved_connection(cx) {
            return;
        }
        let profiles: Vec<_> = profiles.iter().filter(|profile| profile.supports_saved_tls_update()).cloned().collect();
        if profiles.is_empty() {
            return;
        }
        let items = profiles.iter().map(|profile| saved::profile_item(profile, &self.postgres.policy)).collect();
        let picker = cx.new(|cx| Picker::new(vec![Source::List { prefix: "", items }], t("Update saved TLS trust"), "", None, cx));
        self.set_postgres_picker(
            picker,
            move |page, _, pick, window, cx| {
                if let Pick::Item { index, .. } = pick
                    && let Some(profile) = profiles.get(index)
                    && page.can_edit_disconnected_saved_connection(cx)
                {
                    page.prompt_saved_tls(store.clone(), profile.clone(), window, cx);
                }
            },
            window,
            cx,
        );
    }

    fn prompt_saved_tls(&mut self, store: Store, profile: Profile, window: &mut Window, cx: &mut Context<Self>) {
        self.postgres.notice = None;
        let engine = profile.endpoint.engine;
        let system_trust = engine == Engine::SqlServer || !recovery_runner::requires_explicit_ca(engine);
        let mut items = Vec::with_capacity(2);
        if system_trust {
            items.push(pick_item(t("Use system trust store"), None));
        }
        items.push(pick_item(t("Choose a PEM CA certificate…"), None));
        let picker = cx.new(|cx| {
            Picker::new(vec![Source::List { prefix: "", items }], t("Database connection security"), "", None, cx)
                .with_message(tf("Verify the new TLS trust for {} before saving it.", &[&profile.name]))
        });
        self.set_postgres_picker(
            picker,
            move |page, _, pick, window, cx| {
                if !page.can_edit_disconnected_saved_connection(cx) {
                    return;
                }
                match pick {
                    Pick::Item { index: 0, .. } if system_trust => page.verify_saved_tls(store.clone(), profile.clone(), None, window, cx),
                    Pick::Item { index, .. } if index == usize::from(system_trust) => page.choose_saved_ca(store.clone(), profile.clone(), window, cx),
                    _ => {}
                }
            },
            window,
            cx,
        );
    }

    fn choose_saved_ca(&mut self, store: Store, profile: Profile, window: &mut Window, cx: &mut Context<Self>) {
        self.dismiss_postgres_picker(window, cx);
        let (id, _) = self.postgres.start_work(WorkKind::Certificate);
        let selection = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(t("Choose a PEM CA certificate…").into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = match selection.await {
                Ok(Ok(Some(paths))) => {
                    if let Some(path) = paths.into_iter().next() {
                        Some(cx.background_spawn(async move { read_ca(&path) }).await)
                    } else {
                        None
                    }
                }
                Ok(Err(_)) => Some(Err(std::io::Error::other("certificate selection failed"))),
                _ => None,
            };
            this.update_in(cx, |page, window, cx| {
                if !page.postgres.finish_work(id) || !page.can_edit_disconnected_saved_connection(cx) {
                    return;
                }
                match result {
                    Some(Ok(ca)) => page.verify_saved_tls(store, profile, Some(ca), window, cx),
                    failure => {
                        page.prompt_saved_tls(store, profile, window, cx);
                        if failure.is_some() {
                            page.postgres.notice = Some(Notice::InvalidCertificate);
                        }
                        cx.notify();
                    }
                }
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn verify_saved_tls(&mut self, store: Store, profile: Profile, ca: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_edit_disconnected_saved_connection(cx) || !profile.supports_saved_tls_update() {
            return;
        }
        self.dismiss_postgres_picker(window, cx);
        if !driver::available() {
            self.postgres.notice = Some(Notice::Failed(driver::ProbeError::Unavailable));
            cx.notify();
            return;
        }
        let (id, cancellation) = self.postgres.start_work(WorkKind::VerifyingTlsTrust);
        let target = profile.clone();
        // Hold the same catalog lease used by password rotation while verifying the stored credential.
        let acquire = cx.background_spawn(async move {
            let transaction = store.transaction().map_err(|_| Notice::ProfileSaveFailed)?;
            let key = transaction.current_saved_tls_key(&target).map_err(|_| Notice::TlsTrustProfileChanged)?;
            Ok::<_, Notice>((transaction, key))
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = async {
                let (transaction, key) = acquire.await?;
                let cancelled = || Notice::Failed(driver::ProbeError::Cancelled);
                let read = this
                    .update_in(cx, |page, _, cx| page.saved_tls_verification_pending(id, cx).then(|| password::read_saved_password(cx, &key)))
                    .ok()
                    .flatten()
                    .ok_or_else(cancelled)?;
                let password = read
                    .await
                    .ok()
                    .flatten()
                    .filter(|(account, _)| account == &profile.endpoint.user)
                    .and_then(|(_, bytes)| String::from_utf8(bytes).ok())
                    .ok_or(Notice::KeychainUnavailable)?;
                let endpoint = profile.endpoint.clone();
                let (ca, verified) = cx
                    .background_spawn(async move {
                        let result = driver::verify(endpoint, password, ca.as_deref(), &cancellation);
                        (ca, result)
                    })
                    .await;
                verified.map_err(Notice::Failed)?;
                this.update_in(cx, |page, _, cx| {
                    if !page.saved_tls_verification_pending(id, cx) {
                        return None;
                    }
                    page.postgres.work.as_mut()?.kind = WorkKind::SavingTlsTrust;
                    cx.notify();
                    Some(cx.background_spawn(async move { transaction.replace_saved_ca(&profile, ca).map_err(|_| Notice::ProfileSaveFailed) }))
                })
                .ok()
                .flatten()
                .ok_or_else(cancelled)?
                .await
            }
            .await;
            this.update_in(cx, |page, _, cx| {
                let saving = page.postgres.work.as_ref().is_some_and(|work| matches!(work.kind, WorkKind::SavingTlsTrust));
                if !page.postgres.finish_work(id) {
                    return;
                }
                if saving {
                    page.refresh_saved_connection_list(cx);
                }
                page.postgres.notice = Some(match result {
                    Ok(()) => {
                        recovery_runner::wake(cx);
                        Notice::TlsTrustUpdated
                    }
                    Err(notice) => notice,
                });
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn saved_tls_verification_pending(&self, id: u64, cx: &App) -> bool {
        self.postgres.work.as_ref().is_some_and(|work| work.id == id && matches!(work.kind, WorkKind::VerifyingTlsTrust) && !work.cancellation.is_cancelled())
            && !self.postgres.connected()
            && cx.global::<Settings>().database_enabled
    }
}
