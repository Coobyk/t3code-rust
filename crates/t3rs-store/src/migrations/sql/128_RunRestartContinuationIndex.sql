CREATE INDEX orchestration_v2_projection_runs_restart_continuation_idx
ON orchestration_v2_projection_runs(
  thread_id, json_extract(payload_json, '$.restartContinuationOfRunId'), ordinal
)
WHERE json_valid(payload_json)
  AND json_extract(payload_json, '$.restartContinuationOfRunId') IS NOT NULL
