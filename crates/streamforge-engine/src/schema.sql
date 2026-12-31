CREATE TABLE IF NOT EXISTS jobs (
    id TEXT PRIMARY KEY NOT NULL,
    tenant TEXT NOT NULL,
    request TEXT NOT NULL,
    idempotency_key TEXT,
    state TEXT NOT NULL CHECK(state IN ('queued','running','completed','failed','cancelled','expired')),
    priority INTEGER NOT NULL,
    attempts INTEGER NOT NULL DEFAULT 0,
    cancel_requested INTEGER NOT NULL DEFAULT 0,
    held_bytes INTEGER NOT NULL DEFAULT 0,
    cleanup_needed INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    next_at INTEGER NOT NULL,
    finished_at INTEGER,
    expires_at INTEGER,
    progress TEXT NOT NULL,
    error TEXT,
    artifacts TEXT NOT NULL DEFAULT '[]',
    UNIQUE(tenant, idempotency_key)
);
CREATE INDEX IF NOT EXISTS jobs_state_claim ON jobs(state, next_at, priority, created_at);
CREATE INDEX IF NOT EXISTS jobs_tenant_history ON jobs(tenant, created_at DESC, id DESC);
CREATE INDEX IF NOT EXISTS jobs_tenant_state ON jobs(tenant, state);
CREATE INDEX IF NOT EXISTS jobs_expiry ON jobs(state, expires_at);
CREATE TABLE IF NOT EXISTS outbox (
    job_id TEXT PRIMARY KEY NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
    tenant TEXT NOT NULL,
    payload TEXT NOT NULL,
    attempts INTEGER NOT NULL DEFAULT 0,
    next_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS outbox_due ON outbox(next_at);
