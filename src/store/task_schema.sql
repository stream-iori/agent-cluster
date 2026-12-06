CREATE TABLE IF NOT EXISTS tasks (
    task_id TEXT PRIMARY KEY,
    worker_id TEXT NOT NULL DEFAULT 'default' REFERENCES workers(id),
    project_id TEXT NOT NULL DEFAULT 'default',
    idempotency_key TEXT NOT NULL,
    spec_hash TEXT NOT NULL,
    spec_json TEXT NOT NULL,
    repo TEXT,
    base_commit TEXT NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('queued', 'assigned', 'running', 'completed', 'failed')),
    phase TEXT NOT NULL CHECK (phase IN (
        'queued', 'preparing', 'creating_thread', 'thread_ready', 'dispatching', 'running', 'settling', 'finished'
    )),
    attention TEXT,
    reason TEXT,
    thread_id TEXT UNIQUE,
    turn_id TEXT,
    native_status TEXT,
    settlement_json TEXT,
    submitted_at_ms INTEGER NOT NULL,
    started_at_ms INTEGER,
    updated_at_ms INTEGER NOT NULL,
    finished_at_ms INTEGER,
    UNIQUE (project_id, idempotency_key)
);
