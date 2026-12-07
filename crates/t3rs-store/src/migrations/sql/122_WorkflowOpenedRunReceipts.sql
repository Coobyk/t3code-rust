CREATE TABLE workflow_opened_run_receipts (
  workflow TEXT NOT NULL,
  idempotency_key TEXT NOT NULL,
  PRIMARY KEY (workflow, idempotency_key)
) WITHOUT ROWID
