//! Composer drafts: one per thread or per unsent draft thread, kept across restarts.
//!
//! The store holds no file handles: the host serializes `DraftStore` under
//! `DRAFT_STORAGE_KEY` off the UI thread whenever `take_dirty` reports a change.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

pub const DRAFT_STORAGE_KEY: &str = "t3code:composer-drafts:v1";

/// Drafts kept at most; the least recently edited empty-handed ones go first.
pub const MAX_DRAFTS: usize = 500;

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadRef {
    pub environment_id: String,
    pub thread_id: String,
}

/// Where a draft belongs. Keys match upstream's storage: `environment:thread` or a draft id.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum DraftTarget {
    Thread(ThreadRef),
    Draft(String),
}

impl DraftTarget {
    pub fn key(&self) -> String {
        match self {
            Self::Thread(thread) => format!("{}:{}", thread.environment_id, thread.thread_id),
            Self::Draft(draft_id) => draft_id.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ComposerDraft {
    pub prompt: String,
    /// Attachment ids; the bytes live outside the draft.
    pub attachments: Vec<String>,
    pub updated_at: u64,
}

impl ComposerDraft {
    pub fn has_user_content(&self) -> bool {
        !self.prompt.trim().is_empty() || !self.attachments.is_empty()
    }
}

/// A thread that exists only locally until its first message is sent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DraftThread {
    pub environment_id: String,
    pub thread_id: String,
    pub project_id: String,
    pub created_at: u64,
    /// Set while the first send is on its way: the view stays mounted on this draft.
    #[serde(default)]
    pub promoted_to: Option<ThreadRef>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DraftStore {
    drafts_by_thread_key: BTreeMap<String, ComposerDraft>,
    draft_threads_by_thread_key: BTreeMap<String, DraftThread>,
    /// Where a finished promotion sent its draft id. Not persisted: after a restart the
    /// route resolves from the server thread.
    #[serde(skip)]
    promoted_redirects: BTreeMap<String, ThreadRef>,
    #[serde(skip)]
    dirty: bool,
}

impl DraftStore {
    pub fn draft(&self, target: &DraftTarget) -> Option<&ComposerDraft> {
        self.drafts_by_thread_key.get(&target.key())
    }

    pub fn prompt(&self, target: &DraftTarget) -> &str {
        self.draft(target).map_or("", |draft| draft.prompt.as_str())
    }

    pub fn draft_thread(&self, draft_id: &str) -> Option<&DraftThread> {
        self.draft_threads_by_thread_key.get(draft_id)
    }

    pub fn draft_threads(&self) -> impl Iterator<Item = (&String, &DraftThread)> {
        self.draft_threads_by_thread_key.iter()
    }

    /// True once since the last change that needs writing.
    pub fn take_dirty(&mut self) -> bool {
        std::mem::take(&mut self.dirty)
    }

    pub fn set_prompt(&mut self, target: &DraftTarget, prompt: &str, now: u64) {
        let key = target.key();
        if self
            .drafts_by_thread_key
            .get(&key)
            .map_or("", |d| d.prompt.as_str())
            == prompt
        {
            return;
        }
        let draft = self.drafts_by_thread_key.entry(key.clone()).or_default();
        draft.prompt = prompt.to_owned();
        draft.updated_at = now;
        if !draft.has_user_content() {
            self.drafts_by_thread_key.remove(&key);
        }
        self.enforce_bound();
        self.dirty = true;
    }

    fn enforce_bound(&mut self) {
        while self.drafts_by_thread_key.len() > MAX_DRAFTS {
            let oldest = self
                .drafts_by_thread_key
                .iter()
                .min_by_key(|(_, draft)| draft.updated_at)
                .map(|(key, _)| key.clone());
            match oldest {
                Some(key) => self.drafts_by_thread_key.remove(&key),
                None => break,
            };
        }
    }

    /// Takes the draft for sending. The caller keeps it to restore if the send fails.
    pub fn take_for_send(&mut self, target: &DraftTarget) -> Option<ComposerDraft> {
        let draft = self.drafts_by_thread_key.remove(&target.key())?;
        self.dirty = true;
        Some(draft)
    }

    /// A send failed: the draft comes back unless the user already typed a new one.
    pub fn restore_after_failed_send(&mut self, target: &DraftTarget, draft: ComposerDraft) {
        let key = target.key();
        if self
            .drafts_by_thread_key
            .get(&key)
            .is_some_and(ComposerDraft::has_user_content)
        {
            return;
        }
        self.drafts_by_thread_key.insert(key, draft);
        self.dirty = true;
    }

    pub fn create_draft_thread(&mut self, draft_id: &str, thread: DraftThread) {
        self.draft_threads_by_thread_key
            .insert(draft_id.to_owned(), thread);
        self.dirty = true;
    }

    /// The first send started. The draft thread stays so the open view does not remount.
    pub fn mark_promoting(&mut self, draft_id: &str) -> Option<ThreadRef> {
        let thread = self.draft_threads_by_thread_key.get_mut(draft_id)?;
        let target = ThreadRef {
            environment_id: thread.environment_id.clone(),
            thread_id: thread.thread_id.clone(),
        };
        if thread.promoted_to.as_ref() != Some(&target) {
            thread.promoted_to = Some(target.clone());
            self.dirty = true;
        }
        Some(target)
    }

    /// The server thread arrived: drop the draft thread and remember where it went.
    pub fn finalize_promotion(&mut self, draft_id: &str) -> Option<ThreadRef> {
        let promoted = self
            .draft_threads_by_thread_key
            .get(draft_id)?
            .promoted_to
            .clone()?;
        self.draft_threads_by_thread_key.remove(draft_id);
        // Text typed during the promotion follows the thread.
        if let Some(draft) = self.drafts_by_thread_key.remove(draft_id) {
            self.drafts_by_thread_key
                .entry(DraftTarget::Thread(promoted.clone()).key())
                .or_insert(draft);
        }
        self.promoted_redirects
            .insert(draft_id.to_owned(), promoted.clone());
        self.dirty = true;
        Some(promoted)
    }

    /// The first send failed for good: the draft thread is a plain draft again.
    pub fn cancel_promotion(&mut self, draft_id: &str) {
        if let Some(thread) = self.draft_threads_by_thread_key.get_mut(draft_id) {
            if thread.promoted_to.take().is_some() {
                self.dirty = true;
            }
        }
    }

    pub fn is_promoting(&self, draft_id: &str) -> bool {
        self.draft_thread(draft_id)
            .is_some_and(|thread| thread.promoted_to.is_some())
    }

    /// Where a draft lives now: its thread once promoted, itself while it exists, or
    /// `None` once it was discarded.
    pub fn resolve_live_target(&self, draft_id: &str) -> Option<DraftTarget> {
        if let Some(promoted) = self.promoted_redirects.get(draft_id) {
            return Some(DraftTarget::Thread(promoted.clone()));
        }
        self.draft_thread(draft_id)
            .map(|_| DraftTarget::Draft(draft_id.to_owned()))
    }

    pub fn discard_draft_thread(&mut self, draft_id: &str) {
        let removed_thread = self.draft_threads_by_thread_key.remove(draft_id).is_some();
        let removed_draft = self.drafts_by_thread_key.remove(draft_id).is_some();
        self.dirty |= removed_thread || removed_draft;
    }

    /// Removing an environment clears everything drafted for it.
    pub fn clear_environment(&mut self, environment_id: &str) {
        let prefix = format!("{environment_id}:");
        let before = (
            self.drafts_by_thread_key.len(),
            self.draft_threads_by_thread_key.len(),
        );
        let draft_ids: Vec<String> = self
            .draft_threads_by_thread_key
            .iter()
            .filter(|(_, thread)| thread.environment_id == environment_id)
            .map(|(draft_id, _)| draft_id.clone())
            .collect();
        for draft_id in &draft_ids {
            self.draft_threads_by_thread_key.remove(draft_id);
            self.drafts_by_thread_key.remove(draft_id);
        }
        self.drafts_by_thread_key
            .retain(|key, _| !key.starts_with(&prefix));
        self.promoted_redirects
            .retain(|_, target| target.environment_id != environment_id);
        if before
            != (
                self.drafts_by_thread_key.len(),
                self.draft_threads_by_thread_key.len(),
            )
        {
            self.dirty = true;
        }
    }
}
