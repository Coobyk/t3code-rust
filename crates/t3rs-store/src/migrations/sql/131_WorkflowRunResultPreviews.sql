CREATE TABLE workflow_run_result_previews (
  run_id TEXT PRIMARY KEY NOT NULL REFERENCES workflow_runs(run_id) ON DELETE CASCADE,
  preview_json TEXT NOT NULL
) WITHOUT ROWID
