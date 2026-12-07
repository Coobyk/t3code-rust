CREATE INDEX IF NOT EXISTS orchestration_v2_projection_run_attempts_superseded_idx
ON orchestration_v2_projection_run_attempts(thread_id, run_id, root_node_id)
WHERE status = 'superseded'
