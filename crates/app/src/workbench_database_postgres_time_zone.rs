//! Configure an optional fixed UTC offset for MySQL-family connections.

use super::*;
use profiles::Store;

impl DatabasePage {
    pub(super) fn prompt_mysql_session_time_zone(
        &mut self,
        endpoint: Endpoint,
        mut confirm: impl FnMut(&mut Self, Endpoint, &mut Window, &mut Context<Self>) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.postgres.notice = None;
        let initial = endpoint.mysql_session_time_zone().unwrap_or_default();
        let source = Source::Input { verb: t("Apply"), kind: InputKind::Text };
        let picker = cx.new(|cx| {
            Picker::new(vec![source], t("Session UTC offset"), initial, None, cx)
                .with_message(t("Enter an offset such as +00:00. Leave it blank to use the server default."))
        });
        self.set_postgres_picker(
            picker,
            move |page, picker, _, window, cx| {
                let input = picker.read(cx).query().trim();
                let Some(endpoint) = endpoint.clone().with_mysql_session_time_zone((!input.is_empty()).then_some(input)) else {
                    page.postgres.notice = Some(Notice::InvalidSessionTimeZone);
                    cx.notify();
                    return;
                };
                page.postgres.notice = None;
                confirm(page, endpoint, window, cx);
            },
            window,
            cx,
        );
    }

    pub(super) fn pick_saved_mysql_session_time_zone(&mut self, store: Store, profiles: &[Profile], window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_edit_disconnected_saved_connection(cx) {
            return;
        }
        let profiles: Vec<_> = profiles.iter().filter(|profile| profile.endpoint.engine == Engine::Mysql).cloned().collect();
        let items = profiles.iter().map(|profile| saved::profile_item(profile, &self.postgres.policy)).collect();
        let picker = cx.new(|cx| Picker::new(vec![Source::List { prefix: "", items }], t("Change saved session time zone"), "", None, cx));
        self.set_postgres_picker(
            picker,
            move |page, _, pick, window, cx| {
                if let Pick::Item { index, .. } = pick
                    && let Some(profile) = profiles.get(index)
                    && page.can_edit_disconnected_saved_connection(cx)
                {
                    let (store, profile) = (store.clone(), profile.clone());
                    page.prompt_mysql_session_time_zone(
                        profile.endpoint.clone(),
                        move |page, endpoint, window, cx| page.save_mysql_session_time_zone(store.clone(), profile.clone(), endpoint, window, cx),
                        window,
                        cx,
                    );
                }
            },
            window,
            cx,
        );
    }

    fn save_mysql_session_time_zone(&mut self, store: Store, profile: Profile, endpoint: Endpoint, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_edit_disconnected_saved_connection(cx) {
            return;
        }
        self.dismiss_postgres_picker(window, cx);
        let (id, _) = self.postgres.start_work(WorkKind::Profiles);
        let transaction = cx.background_spawn(async move { store.update_mysql_session_time_zone(&profile, endpoint.mysql_session_time_zone()) });
        cx.spawn_in(window, async move |this, cx| {
            let result = transaction.await;
            this.update_in(cx, |page, _, cx| {
                if page.postgres.finish_work(id) {
                    page.postgres.notice = Some(if result.is_ok() { Notice::ProfileSaved } else { Notice::ProfileSaveFailed });
                    page.refresh_saved_connection_list(cx);
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
        cx.notify();
    }
}
