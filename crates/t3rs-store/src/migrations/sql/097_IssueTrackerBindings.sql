CREATE TABLE IF NOT EXISTS issue_tracker_bindings (
  project_id TEXT PRIMARY KEY,
  tracker TEXT NOT NULL,
  scope TEXT NOT NULL,
  updated_at TEXT NOT NULL
) WITHOUT ROWID
