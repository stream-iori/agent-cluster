CREATE TABLE IF NOT EXISTS workers (id TEXT PRIMARY KEY);
INSERT OR IGNORE INTO workers (id) VALUES ('default');


DROP INDEX IF EXISTS single_active_task;
DROP INDEX IF EXISTS active_worker_task;
CREATE UNIQUE INDEX IF NOT EXISTS occupied_worker ON tasks (worker_id) WHERE finished_at_ms IS NULL AND phase <> 'queued';
CREATE INDEX IF NOT EXISTS tasks_by_project_date ON tasks(project_id, submitted_at_ms DESC, task_id DESC);
CREATE INDEX IF NOT EXISTS queued_tasks ON tasks(submitted_at_ms, task_id) WHERE phase = 'queued';

CREATE TABLE IF NOT EXISTS runtime_backend (namespace TEXT PRIMARY KEY, codex_home TEXT NOT NULL);

CREATE TABLE IF NOT EXISTS artifacts (
    artifact_id TEXT PRIMARY KEY,
    task_id TEXT NOT NULL REFERENCES tasks(task_id),
    kind TEXT NOT NULL CHECK (kind IN ('change_set', 'help_text', 'prompt_text', 'evaluation', 'choices', 'steer_input', 'change_set_manifest', 'review')),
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

CREATE TABLE IF NOT EXISTS dispatch_identities (
    task_id TEXT PRIMARY KEY REFERENCES tasks(task_id),
    client_message_id TEXT NOT NULL UNIQUE
);

CREATE TABLE IF NOT EXISTS steer_actions (
    action_id TEXT PRIMARY KEY,
    task_id TEXT NOT NULL REFERENCES tasks(task_id),
    action_key TEXT NOT NULL,
    turn_id TEXT NOT NULL,
    artifact_id TEXT NOT NULL REFERENCES artifacts(artifact_id),
    state TEXT NOT NULL,
    UNIQUE (task_id, action_key)
);

CREATE TABLE IF NOT EXISTS workspace_reclaims (
    task_id TEXT PRIMARY KEY REFERENCES tasks(task_id),
    requested_at_ms INTEGER NOT NULL,
    removed_at_ms INTEGER
);

CREATE TABLE IF NOT EXISTS repo_captures (
    task_id TEXT PRIMARY KEY REFERENCES tasks(task_id),
    sha256 TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS worker_interventions (
    id INTEGER PRIMARY KEY,
    worker_id TEXT NOT NULL REFERENCES workers(id),
    paused INTEGER NOT NULL,
    reason TEXT NOT NULL,
    recorded_at_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS worker_intervention_latest ON worker_interventions(worker_id,id DESC);
