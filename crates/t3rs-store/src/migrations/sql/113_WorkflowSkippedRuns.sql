CREATE INDEX IF NOT EXISTS workflow_runs_skipped
ON workflow_runs (workflow, started_at)
WHERE status = 'skipped' AND parent_run_id IS NULL
-- statement-break
UPDATE workflow_runs SET input_json = NULL
WHERE status = 'skipped' AND parent_run_id IS NULL AND input_json IS NOT NULL
