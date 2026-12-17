//! Archive drafts only when a saved connection actually leaves the workspace.

use super::*;

impl PostgresPreview {
    pub(super) fn park_sql_drafts(&mut self, cx: &App) {
        let Some(session) = &self.session else { return };
        let Some(owner) = draft_owner(session) else { return };
        let Some(drafts) = session.capture_sql_drafts(cx) else { return };
        self.drafts.park(owner, drafts);
    }

    pub(super) fn replace_sql_drafts(&mut self, session: &mut workspace::Session, window: &mut Window, cx: &mut Context<DatabasePage>) {
        let owner = draft_owner(session);
        let current = self.session.as_ref().and_then(draft_owner);
        let drafts = if owner.is_some() && owner == current {
            // Reconnecting the active profile can transfer directly without evicting a parked profile.
            self.session.as_ref().and_then(|previous| previous.capture_sql_drafts(cx))
        } else {
            let incoming = owner.as_ref().and_then(|owner| self.drafts.take(owner));
            self.park_sql_drafts(cx);
            incoming
        };
        if let Some(drafts) = drafts {
            session.restore_sql_drafts(drafts, window, cx);
        }
    }

    pub(super) fn forget_connection_drafts(&mut self, profile: &profiles::Profile) {
        self.drafts.take(&profile_owner(profile));
    }
}

fn draft_owner(session: &workspace::Session) -> Option<(String, Endpoint)> {
    let profile = session.profile.as_ref()?;
    (profile.endpoint == session.endpoint).then(|| profile_owner(profile))
}

fn profile_owner(profile: &profiles::Profile) -> (String, Endpoint) {
    (profile.id().to_owned(), profile.endpoint.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_sql_drafts_require_both_the_saved_profile_and_its_exact_endpoint() {
        let endpoint = Endpoint::parse_for(Engine::Postgres, "author@example.test:5432 example").unwrap();
        let profile = profiles::Profile::new("First", endpoint.clone(), None, Environment::Development).unwrap();
        let other = profiles::Profile::new("Second", endpoint, None, Environment::Development).unwrap();
        let mut changed = profile.clone();
        changed.endpoint = changed.endpoint.with_ssh_bastion(Some("different-route")).unwrap();

        let owner = profile_owner(&profile);
        let mut cache = drafts::DraftCache::default();
        cache.park(owner.clone(), drafts::Drafts { tabs: vec![drafts::Draft { number: 4, text: "SELECT '🌱'".into() }], active: Some(0) });
        assert!(cache.take(&profile_owner(&other)).is_none());
        assert!(cache.take(&profile_owner(&changed)).is_none());
        let draft = cache.take(&owner).unwrap();
        assert_eq!(draft.active, Some(0));
        assert_eq!(draft.tabs[0].number, 4);
        assert_eq!(draft.tabs[0].text, "SELECT '🌱'");
        assert!(cache.take(&owner).is_none());
    }
}
