ALTER TABLE projection_thread_proposed_plans
ADD COLUMN implemented_at TEXT
-- statement-break
ALTER TABLE projection_thread_proposed_plans
ADD COLUMN implementation_thread_id TEXT
