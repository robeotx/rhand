use crate::adapter::Harness;
use crate::error::RhandError;
use std::collections::BTreeMap;
use std::sync::Arc;

/// The set of harness adapters available to this process.
#[derive(Default, Clone)]
pub struct Registry {
    harnesses: BTreeMap<String, Arc<dyn Harness>>,
}

impl Registry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Later registrations with the same id replace earlier ones (user config
    /// can shadow a built-in).
    pub fn register(&mut self, harness: Arc<dyn Harness>) {
        self.harnesses.insert(harness.id(), harness);
    }

    pub fn get(&self, id: &str) -> Result<Arc<dyn Harness>, RhandError> {
        self.harnesses.get(id).cloned().ok_or_else(|| {
            RhandError::Config(format!(
                "unknown harness '{id}'. Available: {}. Declare custom harnesses under [harnesses.<id>] in config.",
                self.ids().join(", ")
            ))
        })
    }

    pub fn ids(&self) -> Vec<String> {
        self.harnesses.keys().cloned().collect()
    }

    pub fn all(&self) -> Vec<Arc<dyn Harness>> {
        self.harnesses.values().cloned().collect()
    }
}
