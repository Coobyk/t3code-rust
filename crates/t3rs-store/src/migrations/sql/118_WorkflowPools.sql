CREATE TABLE workflow_pool_places (
  seq INTEGER PRIMARY KEY AUTOINCREMENT,
  pool TEXT NOT NULL,
  size INTEGER NOT NULL,
  run_id TEXT NOT NULL,
  name TEXT NOT NULL,
  state TEXT NOT NULL,
  UNIQUE (run_id, name)
)
-- statement-break
CREATE INDEX workflow_pool_places_pool ON workflow_pool_places (pool, state, seq)
