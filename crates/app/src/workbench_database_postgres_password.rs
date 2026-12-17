//! Verify and update the credential of an existing password-based connection.

use super::*;
use profiles::{CatalogTransaction, Store};

struct Target {
    session: gpui::EntityId,
    profile: Profile,
}

impl Target {
    fn active(&self, page: &DatabasePage) -> bool {
        page.postgres.session.as_ref().is_some_and(|session| {
            session.connection_id() == self.session
                && session.profile.as_ref() == Some(&self.profile)
                && session.endpoint == self.profile.endpoint
                && session.ca == self.profile.ca
        })
    }
}

impl DatabasePage {
    pub(super) fn can_update_saved_postgres_password(&self, cx: &App) -> bool {
        !self.busy
            && !self.choosing_file
            && !self.postgres.running()
            && !self.postgres.navigation_blocked()
            && cx.global::<Settings>().database_enabled
            && self.postgres.session.as_ref().is_some_and(|session| {
                session
                    .profile
                    .as_ref()
                    .is_some_and(|profile| !profile.endpoint.client_identity_required() && session.endpoint == profile.endpoint && session.ca == profile.ca)
            })
    }

    pub(super) fn prompt_update_saved_postgres_password(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_update_saved_postgres_password(cx) {
            return;
        }
        let Some(session) = &self.postgres.session else { return };
        let Some(profile) = session.profile.as_ref() else { return };
        let target = Target { session: session.connection_id(), profile: profile.clone() };
        self.postgres.notice = None;
        if session.entered_saved_password {
            let items = vec![pick_item(t("Keep for this session"), None), pick_item(t("Save password"), None)];
            let picker = cx.new(|cx| {
                Picker::new(vec![Source::List { prefix: "", items }], t("Save verified password?"), "", None, cx)
                    .with_message(t("The password will be verified before it is saved to the system credential store."))
            });
            let mut target = Some(target);
            self.set_postgres_picker(
                picker,
                move |page, _, pick, window, cx| {
                    page.dismiss_postgres_picker(window, cx);
                    if matches!(pick, Pick::Item { index: 1, .. })
                        && let Some(target) = target.take().filter(|target| target.active(page))
                        && let Some(password) = page.postgres.session.as_ref().map(|session| session.password.clone())
                    {
                        page.update_saved_postgres_password(target, password, cx);
                    }
                },
                window,
                cx,
            );
        } else {
            let picker = cx.new(|cx| {
                Picker::new(vec![Source::Secret { verb: t("Verify and save password") }], t("New database password"), "", None, cx)
                    .with_message(t("The password will be verified before it is saved to the system credential store."))
            });
            let mut target = Some(target);
            self.set_postgres_picker(
                picker,
                move |page, picker, _, window, cx| {
                    let password = picker.read(cx).query().to_owned();
                    picker.update(cx, |picker, cx| picker.set_query(String::new(), cx));
                    page.dismiss_postgres_picker(window, cx);
                    if let Some(target) = target.take() {
                        page.update_saved_postgres_password(target, password, cx);
                    }
                },
                window,
                cx,
            );
        }
    }

    fn update_saved_postgres_password(&mut self, target: Target, password: String, cx: &mut Context<Self>) {
        if !self.can_update_saved_postgres_password(cx) || !target.active(self) {
            return;
        }
        let (id, cancellation) = self.postgres.start_work(WorkKind::VerifyingPassword);
        let verify = {
            let profile = target.profile.clone();
            let secret = password.clone();
            let cancellation = cancellation.clone();
            cx.background_spawn(async move { verify_while_locked(&profile, secret, &cancellation) })
        };
        cx.spawn(async move |page, cx| {
            let result = match verify.await {
                Ok((transaction, key)) => commit_password_update(&page, id, &target, &key, &password, transaction, cx).await,
                Err(notice) => Err(notice),
            };
            page.update(cx, |page, cx| {
                if !page.postgres.finish_work(id) || !target.active(page) {
                    return;
                }
                if !cx.global::<Settings>().database_enabled {
                    page.postgres.stop(cx);
                    cx.notify();
                    return;
                }
                page.postgres.notice = Some(match result {
                    Ok(()) => {
                        if let Some(session) = page.postgres.session.as_mut() {
                            session.password = password;
                            session.entered_saved_password = false;
                        }
                        recovery_runner::wake(cx);
                        Notice::PasswordUpdated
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

    fn password_update_pending(&self, id: u64, target: &Target, cx: &App) -> bool {
        self.postgres.work.as_ref().is_some_and(|work| work.id == id && matches!(work.kind, WorkKind::VerifyingPassword) && !work.cancellation.is_cancelled())
            && target.active(self)
            && cx.global::<Settings>().database_enabled
    }
}

fn verify_while_locked(profile: &Profile, password: String, cancellation: &QueryCancellation) -> Result<(CatalogTransaction, String), Notice> {
    let store = Store::open_default().map_err(|_| Notice::ProfilesUnavailable)?;
    // Serialize verification and vault writes with other connection changes.
    // The same profile ID can survive several password rotations.
    let transaction = store.transaction().map_err(|_| Notice::ProfileSaveFailed)?;
    let key = transaction.current_password_key(profile).map_err(|_| Notice::PasswordProfileChanged)?;
    driver::verify(profile.endpoint.clone(), password, profile.ca.as_deref(), cancellation).map_err(Notice::Failed)?;
    Ok((transaction, key))
}

async fn commit_password_update(
    page: &gpui::WeakEntity<DatabasePage>,
    id: u64,
    target: &Target,
    key: &str,
    password: &str,
    transaction: CatalogTransaction,
    cx: &mut gpui::AsyncApp,
) -> Result<(), Notice> {
    let cancelled = || Notice::Failed(driver::ProbeError::Cancelled);
    let read =
        page.update(cx, |page, cx| page.password_update_pending(id, target, cx).then(|| read_saved_password(cx, key))).ok().flatten().ok_or_else(cancelled)?;
    let current = read.await.map_err(|_| Notice::KeychainUnavailable)?;
    if current.is_some_and(|(account, _)| account != target.profile.endpoint.user) {
        return Err(Notice::KeychainUnavailable);
    }
    let write = page
        .update(cx, |page, cx| {
            if !page.password_update_pending(id, target, cx) {
                return None;
            }
            page.postgres.work.as_mut()?.kind = WorkKind::SavingPassword;
            let write = write_saved_password(cx, key, &target.profile.endpoint.user, password.as_bytes());
            cx.notify();
            Some(write)
        })
        .ok()
        .flatten()
        .ok_or_else(cancelled)?;
    let result = write.await.map_err(|_| Notice::KeychainUnavailable);
    drop(transaction);
    result
}

pub(super) fn read_saved_password(cx: &App, key: &str) -> gpui::Task<gpui::Result<Option<(String, Vec<u8>)>>> {
    #[cfg(all(test, target_os = "macos"))]
    if let Some(credential) = cx.try_global::<tests::MacPasswordVault>() {
        return gpui::Task::ready(credential.read(key));
    }
    #[cfg(test)]
    if let Some(credential) = cx.try_global::<recovery_runner::TestCredential>().filter(|credential| credential.key == key) {
        return gpui::Task::ready(Ok(Some((credential.account.clone(), credential.password.clone()))));
    }
    cx.read_credentials(key)
}

fn write_saved_password(cx: &mut App, key: &str, account: &str, password: &[u8]) -> gpui::Task<gpui::Result<()>> {
    #[cfg(all(test, target_os = "macos"))]
    if let Some(credential) = cx.try_global::<tests::MacPasswordVault>() {
        return gpui::Task::ready(credential.upsert(key, account, password));
    }
    #[cfg(test)]
    if cx.try_global::<recovery_runner::TestCredential>().is_some_and(|credential| credential.key == key && credential.account == account) {
        cx.global_mut::<recovery_runner::TestCredential>().password = password.to_vec();
        return gpui::Task::ready(Ok(()));
    }
    cx.write_credentials(key, account, password)
}

#[cfg(test)]
#[path = "workbench_database_postgres_password_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "workbench_database_postgres_password_mysql_tests.rs"]
mod mysql_tests;
