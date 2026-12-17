//! In-memory tab identity and lifetime for the native Database Manager.

use database::Relation;

use crate::i18n::{t, tf};

pub(super) const MAX_SQL_TABS: usize = 8;
pub(super) const MAX_DATA_TABS: usize = 16;

/// Tooltip of the New SQL tab button: at the cap the disabled button says why.
pub(super) fn new_sql_tab_hint(enabled: bool) -> String {
    if enabled { t("New SQL tab").into() } else { tf("Up to {} SQL tabs can be open. Close one to open another.", &[&MAX_SQL_TABS]) }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum TabKind {
    Data(Relation),
    Sql,
}

pub(super) struct DatabaseTab<T> {
    pub(super) id: u64,
    pub(super) kind: TabKind,
    pub(super) state: T,
}

pub(super) struct DatabaseTabs<T> {
    tabs: Vec<DatabaseTab<T>>,
    active: Option<u64>,
    next_id: u64,
}

impl<T> Default for DatabaseTabs<T> {
    fn default() -> Self {
        Self { tabs: Vec::new(), active: None, next_id: 1 }
    }
}

impl<T> DatabaseTabs<T> {
    pub(super) fn tabs(&self) -> &[DatabaseTab<T>] {
        &self.tabs
    }

    pub(super) fn active(&self) -> Option<&DatabaseTab<T>> {
        self.get(self.active?)
    }

    pub(super) fn get(&self, id: u64) -> Option<&DatabaseTab<T>> {
        self.tabs.iter().find(|tab| tab.id == id)
    }

    pub(super) fn get_mut(&mut self, id: u64) -> Option<&mut DatabaseTab<T>> {
        self.tabs.iter_mut().find(|tab| tab.id == id)
    }

    pub(super) fn data_id(&self, relation: &Relation) -> Option<u64> {
        self.tabs.iter().find_map(|tab| match &tab.kind {
            TabKind::Data(tab_relation) if tab_relation == relation => Some(tab.id),
            _ => None,
        })
    }

    pub(super) fn can_open_data(&self) -> bool {
        self.next_id < u64::MAX && self.tabs.iter().filter(|tab| matches!(tab.kind, TabKind::Data(_))).count() < MAX_DATA_TABS
    }

    pub(super) fn can_open_sql(&self) -> bool {
        self.next_id < u64::MAX && self.tabs.iter().filter(|tab| tab.kind == TabKind::Sql).count() < MAX_SQL_TABS
    }

    pub(super) fn open_data(&mut self, relation: Relation, state: T) -> Option<u64> {
        if let Some(id) = self.data_id(&relation) {
            self.active = Some(id);
            return Some(id);
        }
        self.can_open_data().then_some(())?;
        self.open(TabKind::Data(relation), state)
    }

    pub(super) fn open_sql(&mut self, state: T) -> Option<u64> {
        self.can_open_sql().then_some(())?;
        self.open(TabKind::Sql, state)
    }

    fn open(&mut self, kind: TabKind, state: T) -> Option<u64> {
        let id = self.next_id;
        self.next_id = id.checked_add(1)?;
        self.tabs.push(DatabaseTab { id, kind, state });
        self.active = Some(id);
        Some(id)
    }

    pub(super) fn select(&mut self, id: u64) -> bool {
        if self.get(id).is_none() {
            return false;
        }
        self.active = Some(id);
        true
    }

    pub(super) fn close(&mut self, id: u64) -> Option<DatabaseTab<T>> {
        let index = self.tabs.iter().position(|tab| tab.id == id)?;
        let closed = self.tabs.remove(index);
        if self.active == Some(id) {
            self.active = self.tabs.get(index).or_else(|| self.tabs.last()).map(|tab| tab.id);
        }
        Some(closed)
    }

    pub(super) fn retain_sql(&mut self) -> &mut [DatabaseTab<T>] {
        self.tabs.retain(|tab| tab.kind == TabKind::Sql);
        if self.active().is_none() {
            self.active = self.tabs.first().map(|tab| tab.id);
        }
        &mut self.tabs
    }

    pub(super) fn clear(&mut self) {
        self.tabs.clear();
        self.active = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn relation(name: impl Into<String>) -> Relation {
        Relation { name: name.into(), kind: database::RelationKind::Table }
    }

    #[test]
    fn selecting_and_reopening_a_relation_preserves_each_tabs_state() {
        let mut tabs = DatabaseTabs::default();
        let orders = tabs.open_data(relation("orders"), "pending").unwrap();
        let sql = tabs.open_sql("draft").unwrap();
        let customers = tabs.open_data(relation("customers"), "customers preview").unwrap();
        tabs.get_mut(orders).unwrap().state = "orders preview";
        assert_eq!(tabs.active().unwrap().id, customers);

        assert_eq!(tabs.open_data(relation("orders"), "replacement"), Some(orders));
        assert_eq!(tabs.active().unwrap().state, "orders preview");
        assert_eq!(tabs.tabs().len(), 3);
        assert!(tabs.select(sql));
        tabs.get_mut(sql).unwrap().state = "edited draft";
        assert_eq!(tabs.close(orders).unwrap().state, "orders preview");
        assert_eq!(tabs.active().unwrap().state, "edited draft");
        tabs.close(sql).unwrap();
        assert_eq!(tabs.active().unwrap().id, customers);
        assert!(!tabs.select(orders));
    }

    #[test]
    fn full_or_replaced_tabs_never_evict_state_or_reuse_identity() {
        let mut tabs = DatabaseTabs::default();
        for index in 0..MAX_SQL_TABS {
            tabs.open_sql(index).unwrap();
        }
        for index in 0..MAX_DATA_TABS {
            tabs.open_data(relation(index.to_string()), index).unwrap();
        }
        let latest = tabs.active().unwrap().id;
        assert!(tabs.open_sql(0).is_none());
        assert!(tabs.open_data(relation("unopened"), 0).is_none());
        assert_eq!(tabs.active().unwrap().id, latest);
        assert_eq!(tabs.open_data(relation("0"), usize::MAX), tabs.data_id(&relation("0")));
        assert_eq!(tabs.active().unwrap().state, 0);
        assert_eq!(tabs.tabs().len(), MAX_SQL_TABS + MAX_DATA_TABS);

        tabs.retain_sql();
        let old_sql_ids = tabs.tabs().iter().map(|tab| tab.id).collect::<Vec<_>>();
        for id in old_sql_ids {
            tabs.close(id);
        }
        assert!(tabs.active().is_none());
        assert!(tabs.get_mut(latest).is_none());
        assert!(tabs.open_sql(0).unwrap() > latest);
    }
}
