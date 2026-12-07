CREATE TABLE IF NOT EXISTS layout_command_approvals (
  project_id TEXT NOT NULL,
  kind TEXT NOT NULL,
  command_hash TEXT NOT NULL,
  approved_at TEXT NOT NULL,
  PRIMARY KEY (project_id, kind)
)
