ALTER TABLE agent_feedback ADD COLUMN error_code TEXT
-- statement-break
CREATE INDEX agent_feedback_problem_idx ON agent_feedback(subject, created_at)
