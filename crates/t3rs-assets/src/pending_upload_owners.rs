//! Which client asked for each pending upload, so only it may delete or reuse it.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crate::clock::Clock;

const ATTACHMENT_UPLOAD_URL_TTL_MS: i64 = t3rs_contracts::ATTACHMENT_UPLOAD_URL_TTL_MS;
// The 24-hour sweep starts at upload completion, possibly one upload-URL lifetime after issue.
const OWNER_TTL_MS: i64 = 24 * 60 * 60 * 1000 + ATTACHMENT_UPLOAD_URL_TTL_MS;

struct Entry {
    owner: String,
    issued_at: i64,
}

/// In-memory ownership records. Bounded by time: every record expires with its upload.
pub struct PendingUploadOwners {
    clock: Arc<dyn Clock>,
    owners: Mutex<HashMap<String, Entry>>,
}

impl PendingUploadOwners {
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        Self {
            clock,
            owners: Mutex::new(HashMap::new()),
        }
    }

    pub fn record(&self, id: &str, owner: &str) {
        let now = self.clock.now_ms();
        let mut owners = self
            .owners
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        owners.retain(|_, entry| now - entry.issued_at <= OWNER_TTL_MS);
        owners.insert(
            id.to_owned(),
            Entry {
                owner: owner.to_owned(),
                issued_at: now,
            },
        );
    }

    pub fn owns(&self, id: &str, owner: &str) -> bool {
        self.owners
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .get(id)
            .is_some_and(|entry| entry.owner == owner)
    }

    pub fn forget(&self, id: &str) {
        self.owners
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .remove(id);
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.owners.lock().unwrap().len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::ManualClock;

    #[test]
    fn tracks_owners_and_forgets() {
        let owners = PendingUploadOwners::new(Arc::new(ManualClock::new(0)));
        owners.record("a", "session-1");
        assert!(owners.owns("a", "session-1"));
        assert!(!owners.owns("a", "session-2"));
        assert!(!owners.owns("b", "session-1"));
        owners.forget("a");
        assert!(!owners.owns("a", "session-1"));
    }

    #[test]
    fn expired_records_are_dropped_on_the_next_record() {
        let clock = Arc::new(ManualClock::new(0));
        let owners = PendingUploadOwners::new(clock.clone());
        owners.record("old", "s");
        clock.set(OWNER_TTL_MS);
        owners.record("edge", "s");
        assert_eq!(owners.len(), 2);
        clock.set(OWNER_TTL_MS + 1);
        owners.record("new", "s");
        assert!(!owners.owns("old", "s"));
        assert!(owners.owns("edge", "s"));
        assert_eq!(owners.len(), 2);
    }
}
