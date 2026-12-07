CREATE INDEX IF NOT EXISTS orchestration_v2_projection_threads_worktree_path_key_idx
ON orchestration_v2_projection_threads(
  CASE WHEN json_valid(payload_json)
    THEN lower(rtrim(replace(trim(json_extract(payload_json, '$.worktreePath')), '\\', '/'), '/'))
  END
)
