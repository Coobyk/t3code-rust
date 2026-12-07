ALTER TABLE projection_threads
ADD COLUMN runtime_mode TEXT NOT NULL DEFAULT 'full-access'
-- statement-break
UPDATE projection_threads
SET runtime_mode = 'full-access'
WHERE runtime_mode IS NULL
