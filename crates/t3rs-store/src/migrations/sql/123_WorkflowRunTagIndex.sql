CREATE INDEX IF NOT EXISTS workflow_runs_status_tags
ON workflow_runs (status, started_at, tags_json)
