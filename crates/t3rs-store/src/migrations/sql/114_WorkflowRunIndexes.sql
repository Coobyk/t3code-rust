DROP INDEX IF EXISTS workflow_runs_status
-- statement-break
CREATE INDEX IF NOT EXISTS workflow_runs_status_started ON workflow_runs (status, started_at)
-- statement-break
CREATE INDEX IF NOT EXISTS workflow_runs_listed ON workflow_runs (started_at)
WHERE NOT (status = 'skipped' AND parent_run_id IS NULL)
-- statement-break
CREATE INDEX IF NOT EXISTS workflow_runs_unfinished ON workflow_runs (workflow, version)
WHERE ended_at IS NULL
