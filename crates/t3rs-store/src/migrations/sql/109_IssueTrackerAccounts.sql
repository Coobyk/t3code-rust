CREATE TABLE IF NOT EXISTS issue_tracker_accounts (
  tracker TEXT NOT NULL,
  account_id TEXT NOT NULL,
  created_at TEXT NOT NULL,
  PRIMARY KEY (tracker, account_id)
) WITHOUT ROWID
-- statement-break
ALTER TABLE issue_tracker_bindings ADD COLUMN account_id TEXT
