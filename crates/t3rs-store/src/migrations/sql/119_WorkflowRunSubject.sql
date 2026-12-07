ALTER TABLE workflow_runs ADD COLUMN subject_kind TEXT
-- statement-break
ALTER TABLE workflow_runs ADD COLUMN subject_key TEXT
-- statement-break
ALTER TABLE workflow_runs ADD COLUMN subject_url TEXT
-- statement-break
ALTER TABLE workflow_runs ADD COLUMN subject_json TEXT
-- statement-break
CREATE INDEX IF NOT EXISTS workflow_runs_subject ON workflow_runs (subject_key)
WHERE subject_key IS NOT NULL
-- statement-break
CREATE INDEX IF NOT EXISTS workflow_runs_subject_url ON workflow_runs (subject_url)
WHERE subject_url IS NOT NULL
