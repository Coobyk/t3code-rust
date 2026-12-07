//! The environment shell: projects and thread rows, kept current from a snapshot plus
//! sequence-ordered deltas.

use serde_json::Value;

use super::row::{self, Row};

/// How much the local shell can be trusted. Only `Live` is authoritative: absence from a
/// cached or synchronizing shell does not mean a thread is gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ShellStatus {
    #[default]
    Empty,
    Cached,
    Synchronizing,
    Live,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ShellSnapshot {
    pub sequence: u64,
    pub projects: Vec<Row>,
    pub threads: Vec<Row>,
    pub archived_threads: Vec<Row>,
    pub older_settled: Option<Value>,
}

impl ShellSnapshot {
    pub fn from_wire(value: &Value) -> Option<Self> {
        let object = value.as_object()?;
        Some(Self {
            sequence: object.get("snapshotSequence")?.as_u64()?,
            projects: row::rows(object.get("projects")),
            threads: row::rows(object.get("threads")),
            archived_threads: row::rows(object.get("archivedThreads")),
            older_settled: object.get("olderSettled").filter(|v| !v.is_null()).cloned(),
        })
    }

    pub fn thread(&self, thread_id: &str) -> Option<&Row> {
        self.threads
            .iter()
            .find(|thread| row::id(thread) == thread_id)
    }

    pub fn project(&self, project_id: &str) -> Option<&Row> {
        self.projects
            .iter()
            .find(|project| row::id(project) == project_id)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Location {
    Active,
    Archive,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ShellChange {
    Cursor,
    ProjectUpdated {
        project: Row,
    },
    ProjectRemoved {
        project_id: String,
    },
    ThreadUpdated {
        location: Location,
        thread: Row,
    },
    ThreadPatched {
        location: Location,
        thread_id: String,
        patch: Row,
    },
    ThreadRemoved {
        thread_id: String,
    },
    /// A delta kind this client does not know. It is skipped without moving the cursor.
    Unknown,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ShellEvent {
    pub sequence: u64,
    pub change: ShellChange,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ShellStreamItem {
    Synchronized {
        through_sequence: Option<u64>,
    },
    SnapshotRequired,
    Snapshot {
        snapshot: ShellSnapshot,
        /// Present on a metadata-only enrichment refresh.
        resolved_repository_identity_roots: Option<Vec<String>>,
    },
    Event(ShellEvent),
}

impl ShellStreamItem {
    pub fn from_wire(value: &Value) -> Option<Self> {
        let object = value.as_object()?;
        let kind = object.get("kind")?.as_str()?;
        match kind {
            "synchronized" => {
                return Some(Self::Synchronized {
                    through_sequence: object.get("throughSequence").and_then(Value::as_u64),
                })
            }
            "snapshot-required" => return Some(Self::SnapshotRequired),
            "snapshot" => {
                return Some(Self::Snapshot {
                    snapshot: ShellSnapshot::from_wire(object.get("snapshot")?)?,
                    resolved_repository_identity_roots: object
                        .get("resolvedRepositoryIdentityRoots")
                        .and_then(Value::as_array)
                        .map(|roots| {
                            roots
                                .iter()
                                .filter_map(Value::as_str)
                                .map(str::to_owned)
                                .collect()
                        }),
                })
            }
            _ => {}
        }
        let sequence = object.get("sequence")?.as_u64()?;
        let location = || match object.get("location").and_then(Value::as_str) {
            Some("active") => Location::Active,
            _ => Location::Archive,
        };
        let text = |key: &str| object.get(key).and_then(Value::as_str).map(str::to_owned);
        let change = match kind {
            "cursor" => ShellChange::Cursor,
            "project.updated" => ShellChange::ProjectUpdated {
                project: row::row(object.get("project")?.clone())?,
            },
            "project.removed" => ShellChange::ProjectRemoved {
                project_id: text("projectId")?,
            },
            "thread.updated" => ShellChange::ThreadUpdated {
                location: location(),
                thread: row::row(object.get("thread")?.clone())?,
            },
            "thread.patched" => ShellChange::ThreadPatched {
                location: location(),
                thread_id: text("threadId")?,
                patch: row::row(object.get("patch")?.clone())?,
            },
            "thread.removed" => ShellChange::ThreadRemoved {
                thread_id: text("threadId")?,
            },
            _ => ShellChange::Unknown,
        };
        Some(Self::Event(ShellEvent { sequence, change }))
    }
}

/// A project mutation can land with a null identity while an earlier snapshot already
/// resolved it. Keep the prior identity for the same workspace root.
fn retain_repository_identity(previous: Option<&Row>, mut next: Row) -> Row {
    if let Some(previous) = previous {
        if row::is_nullish(&next, "repositoryIdentity")
            && !row::is_nullish(previous, "repositoryIdentity")
            && previous.get("workspaceRoot") == next.get("workspaceRoot")
        {
            next.insert(
                "repositoryIdentity".into(),
                previous["repositoryIdentity"].clone(),
            );
        }
    }
    next
}

/// Overwrites the keys the patch carries. Returns false when nothing changed.
pub fn apply_thread_patch(existing: &mut Row, patch: &Row) -> bool {
    let mut changed = false;
    for (key, value) in patch {
        if existing.get(key) != Some(value) {
            existing.insert(key.clone(), value.clone());
            changed = true;
        }
    }
    changed
}

/// A deferred snapshot arrives without pull request links; such a row keeps its links
/// until they fill in.
pub fn retain_thread_links(previous: Option<&ShellSnapshot>, next: &mut ShellSnapshot) {
    let Some(previous) = previous else { return };
    for thread in &mut next.threads {
        if thread.contains_key("pullRequests") {
            continue;
        }
        if let Some(links) = previous
            .thread(row::id(thread))
            .and_then(|t| t.get("pullRequests"))
        {
            thread.insert("pullRequests".into(), links.clone());
        }
    }
}

/// Merges an incoming snapshot's projects over the previous shell.
///
/// With `resolved_roots` the snapshot is a metadata-only enrichment refresh: structure and
/// sequence never change, and listed roots accept the identity exactly (including null).
pub fn merge_snapshot(
    previous: Option<&ShellSnapshot>,
    mut next: ShellSnapshot,
    resolved_roots: Option<&[String]>,
) -> ShellSnapshot {
    let Some(previous) = previous else {
        return next;
    };
    if let Some(resolved) = resolved_roots {
        let mut merged = previous.clone();
        for project in &mut merged.projects {
            let Some(candidate) = next.project(row::id(project)) else {
                continue;
            };
            if candidate.get("workspaceRoot") != project.get("workspaceRoot") {
                continue;
            }
            let root = row::str_field(project, "workspaceRoot").unwrap_or("");
            let identity = candidate
                .get("repositoryIdentity")
                .cloned()
                .unwrap_or(Value::Null);
            if resolved.iter().any(|r| r == root)
                || (row::is_nullish(project, "repositoryIdentity") && !identity.is_null())
            {
                project.insert("repositoryIdentity".into(), identity);
            }
        }
        return merged;
    }
    next.projects = std::mem::take(&mut next.projects)
        .into_iter()
        .map(|project| {
            let prior = previous.project(row::id(&project));
            retain_repository_identity(prior, project)
        })
        .collect();
    retain_thread_links(Some(previous), &mut next);
    next
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ApplyOutcome {
    pub changed: bool,
    /// A patch arrived for a thread absent from the local shell: the shell must resync.
    pub missing_patch_target: bool,
}

/// Applies ordered deltas. Deltas at or below the shell's sequence are dropped; a patch
/// only lands on an existing row; archive-located deltas remove the row from the shell.
pub fn apply_events(snapshot: &mut ShellSnapshot, events: &[ShellEvent]) -> ApplyOutcome {
    let start = snapshot.sequence;
    let mut missing_patch_target = false;
    for event in events {
        if event.sequence <= snapshot.sequence {
            continue;
        }
        match &event.change {
            ShellChange::Cursor => {}
            ShellChange::ProjectUpdated { project } => {
                let merged =
                    retain_repository_identity(snapshot.project(row::id(project)), project.clone());
                row::upsert(&mut snapshot.projects, merged);
            }
            ShellChange::ProjectRemoved { project_id } => {
                row::remove(&mut snapshot.projects, project_id);
            }
            ShellChange::ThreadUpdated { location, thread } => {
                let thread_id = row::id(thread).to_owned();
                match location {
                    Location::Active => row::upsert(&mut snapshot.threads, thread.clone()),
                    Location::Archive => {
                        row::remove(&mut snapshot.threads, &thread_id);
                    }
                }
                // The archive is queried separately; legacy archive deltas only remove.
                row::remove(&mut snapshot.archived_threads, &thread_id);
            }
            ShellChange::ThreadPatched {
                location,
                thread_id,
                patch,
            } => {
                match location {
                    Location::Active => {
                        let Some(existing) = snapshot
                            .threads
                            .iter_mut()
                            .find(|t| row::id(t) == thread_id)
                        else {
                            missing_patch_target = true;
                            break;
                        };
                        apply_thread_patch(existing, patch);
                    }
                    Location::Archive => {
                        row::remove(&mut snapshot.threads, thread_id);
                    }
                }
                row::remove(&mut snapshot.archived_threads, thread_id);
            }
            ShellChange::ThreadRemoved { thread_id } => {
                row::remove(&mut snapshot.threads, thread_id);
                row::remove(&mut snapshot.archived_threads, thread_id);
            }
            ShellChange::Unknown => continue,
        }
        snapshot.sequence = event.sequence;
    }
    ApplyOutcome {
        changed: snapshot.sequence != start,
        missing_patch_target,
    }
}

/// One environment's shell and how far it can be trusted.
#[derive(Debug, Clone, Default)]
pub struct ShellState {
    pub snapshot: Option<ShellSnapshot>,
    pub status: ShellStatus,
    pub error: Option<String>,
    /// Changes with each authoritative snapshot (not enrichment refreshes).
    pub generation: u64,
}

/// What the caller must do after feeding the shell one stream item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellFollowUp {
    None,
    /// Drop the stream cursor and subscribe again for a full snapshot.
    Resubscribe,
}

impl ShellState {
    /// A shell restored from disk: usable for display, not authoritative.
    pub fn cached(snapshot: ShellSnapshot) -> Self {
        Self {
            snapshot: Some(snapshot),
            status: ShellStatus::Cached,
            ..Self::default()
        }
    }

    /// The connection started synchronizing; a cached shell stays on screen.
    pub fn begin_sync(&mut self) {
        if self.status != ShellStatus::Live {
            self.status = ShellStatus::Synchronizing;
        }
        self.error = None;
    }

    /// The session was lost. Rows stay, but they are no longer authoritative.
    pub fn disconnect(&mut self) {
        self.status = if self.snapshot.is_some() {
            ShellStatus::Cached
        } else {
            ShellStatus::Empty
        };
    }

    pub fn fail(&mut self, error: impl Into<String>) {
        self.error = Some(error.into());
        self.disconnect();
    }

    pub fn apply(&mut self, item: ShellStreamItem) -> ShellFollowUp {
        match item {
            ShellStreamItem::Snapshot {
                snapshot,
                resolved_repository_identity_roots,
            } => {
                let enrichment = resolved_repository_identity_roots.is_some();
                if enrichment && self.snapshot.is_none() {
                    return ShellFollowUp::None;
                }
                self.snapshot = Some(merge_snapshot(
                    self.snapshot.as_ref(),
                    snapshot,
                    resolved_repository_identity_roots.as_deref(),
                ));
                if !enrichment {
                    self.generation += 1;
                    self.status = ShellStatus::Synchronizing;
                }
                ShellFollowUp::None
            }
            ShellStreamItem::Synchronized { .. } => {
                if self.snapshot.is_some() {
                    self.status = ShellStatus::Live;
                    self.error = None;
                }
                ShellFollowUp::None
            }
            ShellStreamItem::SnapshotRequired => {
                self.status = ShellStatus::Synchronizing;
                ShellFollowUp::Resubscribe
            }
            ShellStreamItem::Event(event) => {
                let Some(snapshot) = self.snapshot.as_mut() else {
                    return ShellFollowUp::Resubscribe;
                };
                if apply_events(snapshot, std::slice::from_ref(&event)).missing_patch_target {
                    self.status = ShellStatus::Synchronizing;
                    return ShellFollowUp::Resubscribe;
                }
                ShellFollowUp::None
            }
        }
    }
}
