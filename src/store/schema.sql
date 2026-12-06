CREATE TABLE IF NOT EXISTS workers (id TEXT PRIMARY KEY);
INSERT OR IGNORE INTO workers (id) VALUES ('default');

CREATE TABLE IF NOT EXISTS tasks (
    task_id TEXT PRIMARY KEY,
    worker_id TEXT NOT NULL DEFAULT 'default' REFERENCES workers(id),
    idempotency_key TEXT NOT NULL UNIQUE,
    spec_hash TEXT NOT NULL,
    spec_json TEXT NOT NULL,
    repo TEXT,
    base_commit TEXT NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('assigned', 'running', 'completed', 'failed')),
    phase TEXT NOT NULL CHECK (phase IN (
        'preparing', 'creating_thread', 'thread_ready', 'dispatching', 'running', 'settling', 'finished'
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
    finished_at_ms INTEGER
);

DROP INDEX IF EXISTS single_active_task;
CREATE UNIQUE INDEX IF NOT EXISTS active_worker_task ON tasks (worker_id) WHERE finished_at_ms IS NULL;

CREATE TABLE IF NOT EXISTS artifacts (
    artifact_id TEXT PRIMARY KEY,
    task_id TEXT NOT NULL REFERENCES tasks(task_id),
    kind TEXT NOT NULL CHECK (kind IN ('change_set', 'help_text', 'prompt_text', 'evaluation')),
    sha256 TEXT NOT NULL,
    size_bytes INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS artifacts_by_task ON artifacts (task_id);

CREATE TABLE IF NOT EXISTS task_recovery (
    task_id TEXT PRIMARY KEY REFERENCES tasks(task_id),
    context_json TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS task_cancellations (
    task_id TEXT PRIMARY KEY REFERENCES tasks(task_id),
    requested_at_ms INTEGER NOT NULL,
    interrupt_started INTEGER NOT NULL DEFAULT 0,
    confirmed INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS human_requests (
    request_id TEXT PRIMARY KEY,
    task_id TEXT NOT NULL REFERENCES tasks(task_id),
    connection TEXT NOT NULL,
    rpc_id TEXT NOT NULL,
    method TEXT NOT NULL,
    payload TEXT NOT NULL,
    approval_allowed INTEGER NOT NULL,
    state TEXT NOT NULL DEFAULT 'pending',
    reply TEXT,
    UNIQUE (connection, rpc_id)
);
CREATE INDEX IF NOT EXISTS human_requests_by_task ON human_requests(task_id);
