//! SQL text parked when a native connection leaves the workspace.

use std::collections::VecDeque;

const MAX_SCOPES: usize = 8;
pub(super) const MAX_BYTES: usize = 8 * 1024 * 1024;

pub(super) struct Draft {
    pub(super) number: usize,
    pub(super) text: String,
}

pub(super) struct Drafts {
    pub(super) tabs: Vec<Draft>,
    pub(super) active: Option<usize>,
}

pub(super) struct DraftCache<K> {
    scopes: VecDeque<(K, Drafts)>,
}

impl<K> Default for DraftCache<K> {
    fn default() -> Self {
        Self { scopes: VecDeque::new() }
    }
}

impl<K: Eq> DraftCache<K> {
    pub(super) fn park(&mut self, key: K, drafts: Drafts) {
        self.take(&key);
        let bytes = drafts.bytes();
        if drafts.tabs.is_empty() || bytes > MAX_BYTES {
            return;
        }
        let mut total = self.scopes.iter().map(|(_, value)| value.bytes()).sum::<usize>() + bytes;
        while self.scopes.len() >= MAX_SCOPES || total > MAX_BYTES {
            let Some((_, oldest)) = self.scopes.pop_front() else { break };
            total -= oldest.bytes();
        }
        self.scopes.push_back((key, drafts));
    }

    pub(super) fn take(&mut self, key: &K) -> Option<Drafts> {
        let index = self.scopes.iter().position(|(candidate, _)| candidate == key)?;
        self.scopes.remove(index).map(|(_, drafts)| drafts)
    }
}

impl Drafts {
    fn bytes(&self) -> usize {
        self.tabs.iter().map(|draft| draft.text.len()).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drafts(value: &str) -> Drafts {
        Drafts { tabs: vec![Draft { number: 3, text: value.into() }], active: Some(0) }
    }

    #[test]
    fn draft_cache_takes_exact_scope_and_keeps_recent_scopes() {
        let mut cache = DraftCache::default();
        for scope in 0..=MAX_SCOPES {
            cache.park(scope, drafts(&scope.to_string()));
        }
        assert!(cache.take(&0).is_none());
        let restored = cache.take(&1).unwrap();
        assert_eq!(restored.tabs[0].text, "1");
        assert_eq!(restored.tabs[0].number, 3);
        assert_eq!(restored.active, Some(0));
        assert!(cache.take(&1).is_none());
    }

    #[test]
    fn draft_cache_bounds_total_without_cutting_query_text() {
        let mut cache = DraftCache::default();
        let large = "x".repeat(MAX_BYTES / 2 + 1);
        cache.park("older", drafts(&large));
        cache.park("newer", drafts(&large));
        assert!(cache.take(&"older").is_none());
        assert_eq!(cache.take(&"newer").unwrap().tabs[0].text, large);
    }
}
