use std::{collections::HashMap, sync::Arc};

use json_ui::Catalog;

/// Update history belongs to each custom control in the current session and pack catalog.
#[derive(Default)]
pub struct HungerAnimation {
    session: Option<u64>,
    catalog: Option<Arc<Catalog>>,
    updates: HashMap<String, (Option<u64>, u64)>,
}

impl HungerAnimation {
    /// A new session or catalog creates new native renderer instances.
    pub fn begin(&mut self, session: u64, catalog: &Arc<Catalog>) {
        if self.session != Some(session)
            || self
                .catalog
                .as_ref()
                .is_none_or(|old| !Arc::ptr_eq(old, catalog))
        {
            self.updates.clear();
            self.session = Some(session);
            self.catalog = Some(Arc::clone(catalog));
        }
    }

    /// The update count the next [`Self::advance`] of `key` as `instance` would return.
    pub fn next(&self, key: &str, instance: Option<u64>) -> u64 {
        match self.updates.get(key) {
            Some(&(drawn, updates)) if drawn == instance => updates.wrapping_add(1),
            _ => 1,
        }
    }

    /// The update count `key` was last advanced to, when it has been.
    pub fn current(&self, key: &str) -> Option<u64> {
        self.updates.get(key).map(|&(_, updates)| updates)
    }

    /// Advance only the custom control that survived binding and paint visibility gates.
    pub fn advance(&mut self, key: &str, instance: Option<u64>) -> u64 {
        let updates = &mut self.updates;
        if let Some(value) = updates.get_mut(key) {
            value.1 = if value.0 == instance {
                value.1.wrapping_add(1)
            } else {
                1
            };
            value.0 = instance;
            return value.1;
        }
        updates.insert(key.to_owned(), (instance, 1));
        1
    }
}
