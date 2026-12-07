CREATE INDEX IF NOT EXISTS orchestration_v2_projection_turn_items_message_ordinal_idx
ON orchestration_v2_projection_turn_items(
  thread_id, json_extract(payload_json, '$.messageId'), ordinal
)
WHERE type IN ('user_message', 'assistant_message') AND json_valid(payload_json)
