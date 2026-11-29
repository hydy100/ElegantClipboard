use super::source_app::SourceAppInfo;
use std::{
    collections::{HashMap, VecDeque},
    time::SystemTime,
};

type Stamp = (u64, SystemTime);
pub(super) struct MetadataCache {
    entries: HashMap<String, (Stamp, SourceAppInfo)>,
    order: VecDeque<String>,
    capacity: usize,
}

impl MetadataCache {
    pub(super) fn new(capacity: usize) -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            capacity,
        }
    }

    pub(super) fn resolve(
        &mut self,
        path: &str,
        stamp: Option<Stamp>,
        load: impl FnOnce() -> SourceAppInfo,
    ) -> SourceAppInfo {
        let Some(stamp) = stamp else {
            return load();
        };
        if let Some((previous, value)) = self.entries.get(path) {
            if *previous == stamp {
                return value.clone();
            }
        }
        let value = load();
        if self.capacity == 0 {
            return value;
        }
        if !self.entries.contains_key(path) {
            if self.entries.len() == self.capacity {
                if let Some(oldest) = self.order.pop_front() {
                    self.entries.remove(&oldest);
                }
            }
            self.order.push_back(path.to_string());
        }
        self.entries
            .insert(path.to_string(), (stamp, value.clone()));
        value
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn info(path: &str) -> SourceAppInfo {
        SourceAppInfo {
            app_name: path.into(),
            exe_path: path.into(),
            icon_cache_key: path.into(),
        }
    }
    #[test]
    fn hits_refresh_on_file_update_and_failed_stat_never_reuses_a_value() {
        let mut cache = MetadataCache::new(2);
        let stamp = Some((1, SystemTime::UNIX_EPOCH));
        cache.resolve("a", stamp, || info("old"));
        assert_eq!(
            cache.resolve("a", stamp, || panic!("cache miss")).app_name,
            "old"
        );
        assert_eq!(
            cache
                .resolve("a", Some((2, SystemTime::UNIX_EPOCH)), || info("new"))
                .app_name,
            "new"
        );
        assert_eq!(
            cache.resolve("a", None, || info("uncached")).app_name,
            "uncached"
        );
        cache.resolve("b", stamp, || info("b"));
        cache.resolve("c", stamp, || info("c"));
        assert_eq!(cache.entries.len(), 2);
        assert_eq!(cache.order.len(), 2);
        assert_eq!(
            cache.resolve("a", stamp, || info("evicted")).app_name,
            "evicted"
        );
    }
}
