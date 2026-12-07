CREATE INDEX IF NOT EXISTS orchestration_v2_projection_threads_pull_requests_idx
ON orchestration_v2_projection_threads(updated_at, thread_id, archived_at)
WHERE deleted_at IS NULL
  AND (CASE WHEN json_valid(payload_json) THEN json_type(payload_json, '$.pullRequests[0]') END) IS NOT NULL
