DROP INDEX IF EXISTS orchestration_v2_projection_turn_items_queued_input_idx
-- statement-break
CREATE INDEX orchestration_v2_projection_turn_items_queued_input_idx
ON orchestration_v2_projection_turn_items(run_id)
WHERE type = 'user_message'
  AND json_valid(payload_json)
  AND json_extract(payload_json, '$.inputIntent') = 'queued_turn'
