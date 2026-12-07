CREATE INDEX IF NOT EXISTS orchestration_v2_projection_turn_items_usage_limit_idx
ON orchestration_v2_projection_turn_items(thread_id)
WHERE type = 'error' AND status = 'failed'
  AND CASE WHEN json_valid(payload_json) THEN
    json_extract(payload_json, '$.failure.class') = 'usage_limit'
    ELSE 0 END
