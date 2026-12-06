CREATE TABLE IF NOT EXISTS tasks (
    task_id TEXT PRIMARY KEY,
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

CREATE UNIQUE INDEX IF NOT EXISTS single_active_task ON tasks ((1)) WHERE finished_at_ms IS NULL;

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
