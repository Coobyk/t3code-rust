ALTER TABLE orchestration_v2_projection_turn_items
ADD COLUMN inline_work_output INTEGER NOT NULL DEFAULT 0
-- statement-break
UPDATE orchestration_v2_projection_turn_items
SET inline_work_output = 1
WHERE type = 'dynamic_tool' AND (
  payload_json LIKE '%htmlRender%' OR payload_json LIKE '%t3McpApp%'
  OR payload_json LIKE '%"viewedImagePath"%'
  OR payload_json LIKE '%"toolName":"%delegate_task"%'
  OR payload_json LIKE '%"toolName":"%send_to_user"%'
  OR payload_json LIKE '%sentMessage%')
