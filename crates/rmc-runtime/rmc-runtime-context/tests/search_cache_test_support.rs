use super::*;

impl SearchRuntimeCache {
    #[doc(hidden)]
    pub fn seed_loading_for_test(&self, key: SearchRuntimeCacheKey) {
        self.entries()
            .insert(key, Slot::Loading(Arc::new(LoadDone::default())));
    }

    #[doc(hidden)]
    pub fn is_loading_for_test(&self, key: &SearchRuntimeCacheKey) -> bool {
        matches!(self.entries().get(key), Some(Slot::Loading(_)))
    }
}
